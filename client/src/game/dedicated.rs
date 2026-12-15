//! Opt-in Xbox 1.0.2.1 remote bodies. The net tick publishes data only. All
//! entity and UI operations run on the input-dispatch home thread used by VIper.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::core::{hook, session::GhostView};

#[path = "paint.rs"]
mod paint;
#[path = "grey.rs"]
mod grey;
#[path = "cmd.rs"]
mod cmd_file;
#[path = "stall.rs"]
mod stall;
#[path = "record.rs"]
mod record;
#[path = "objects.rs"]
mod objects;
#[path = "trainer.rs"]
mod trainer;
#[path = "plugin_bridge.rs"]
mod plugin_bridge;
use viper_rt::{
    command::{self as cmd, Args, Handle},
    engine,
    layout::{game as g, Link},
    math::Vec3,
    ui::{Arg, Movie},
};

#[derive(Clone)]
struct Peer {
    id: u8,
    name: String,
    at: Vec3,
    heading: f32,
    /// Raw projection of the tag anchor (may lie outside 0..1); None when behind the camera.
    tag: Option<[f32; 2]>,
    /// Behind the camera: where along the bottom edge (0 left .. 1 right).
    behind_x: Option<f32>,
    /// Camera-to-head distance, metres.
    dist: f32,
    camera: Option<super::Camera>,
    gait: f32,
    velocity: [f32; 3],
    /// The remote player is dead or dying (state flag DEAD).
    dead: bool,
    /// Low 32 bits of the remote player's model hash (0 = unknown: use the local model).
    model: u32,
    /// Held weapon hash (0 = none) and aiming (A78).
    weapon: u32,
    #[allow(dead_code)] // A78: used once B103 brings shots (aim pose)
    aiming: bool,
    /// A105: the camera pitch of an aiming player (radians), when they sent it.
    aim_pitch: Option<f32>,
    /// A102: jumping, climbing or vaulting, crouched.
    jumping: bool,
    climbing: bool,
    crouching: bool,
    /// The vehicle the remote player is in, if any (A70).
    vehicle: Option<revived_proto::VehicleState>,
    /// No fresh state from this player for longer than the extrapolation limit (lost link or a
    /// crashed client): the body and car hold still and the tag dims until they're back or leave.
    lost: bool,
}

/// Tag anchor above the ped's root (≈ pelvis): just over the head.
const TAG_ABOVE_ROOT: f64 = 0.9;

static INTERACTIVE: AtomicBool = AtomicBool::new(false);
static DESIRED: Mutex<Vec<Peer>> = Mutex::new(Vec::new());
static ALERTS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

pub fn announce(alerts: impl Iterator<Item = String>) {
    if let Ok(mut queue) = ALERTS.lock() {
        for alert in alerts {
            if queue.len() == 16 {
                queue.pop_front();
            }
            queue.push_back(alert);
        }
    }
}

static HOME: AtomicU32 = AtomicU32::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);
static WORLD: OnceLock<Mutex<World>> = OnceLock::new();
static LINK: OnceLock<Link> = OnceLock::new();

pub fn publish(views: &[GhostView], camera: Option<&super::Camera>, interactive: bool) {
    INTERACTIVE.store(interactive, Relaxed);
    if let Ok(mut dest) = DESIRED.lock() {
        dest.clear();
        for v in views {
            let [x, y, z] = v.state.pos;
            let at = Vec3::new(x as f32, y as f32, z as f32);
            if at.is_finite() && v.state.heading.is_finite() {
                // A held (Frozen) sample still carries its last velocity; moving along it made a lost
                // driver's car drive on, then warp back. Stand still instead.
                let lost = v.kind == revived_net::SampleKind::Frozen;
                let mut vehicle = v.state.vehicle;
                if lost {
                    if let Some(car) = vehicle.as_mut() {
                        car.vel = [0.0; 3];
                    }
                }
                dest.push(Peer {
                    id: v.id,
                    name: v.name.clone(),
                    at,
                    heading: v.state.heading,
                    camera: camera.copied(),
                    gait: (v.state.move_mode as u8).clamp(1, 3) as f32,
                    velocity: if lost { [0.0; 3] } else { v.state.vel },
                    lost,
                    dead: v.state.has(revived_proto::flags::DEAD),
                    model: v.state.model,
                    vehicle,
                    weapon: v.state.weapon,
                    aiming: v.state.has(revived_proto::flags::AIMING),
                    aim_pitch: if v.state.has(revived_proto::flags::AIMING) { super::pitch_of(v.state.armor) } else { None },
                    jumping: v.state.has(revived_proto::flags::JUMPING),
                    climbing: v.state.has(FLAG_CLIMBING),
                    crouching: v.state.has(FLAG_CROUCHING),
                    tag: None,
                    behind_x: None,
                    dist: f32::NAN,
                });
            }
        }
    }
}

pub fn install(base: usize) -> Result<(), String> {
    // Validate every game function used here in the mapped title. The SDK's
    // structures, virtuals and command signatures are pinned to the same revision.
    let sites = [
        g::CHEAT_PROCESS_PAD_INPUT,
        g::FIND_PLAYER_PED,
        g::GET_ARCHETYPE_FROM_HASH,
        g::PED_PARAMS_INIT,
        g::CREATE_PED_FROM_PARAMS,
        g::PED_POST_CREATE,
        g::STREAMING_REF_RELEASE,
        g::PED_DELETE,
        g::PED_SET_HEALTH,
        g::PED_GET_MAX_HEALTH,
        g::PED_DEATH_STATE,
        g::COLLISION_REQUEST_AT,
        g::GROUND_Z,
        g::HAS_MODEL_LOADED,
        g::MODEL_REQUEST,
        g::MODEL_REQUEST_LOADED,
        g::MODEL_REQUEST_RELEASE,
        g::INVENTORY_GET,
        g::INV_ADD_WEAPON,
        g::INV_FIND_ITEM_BY_DEF,
        g::PED_SET_WEAPONS_ENABLED,
        g::EQUIP_COMPONENT,
        g::EQUIP_REQUEST,
        g::EQUIP_INVENTORY_WEAPON,
        g::EQUIP_SLOTS_GET_WEAPON_HASH,
        g::PED_WEAPON_MGR_COMPONENT,
        g::WEAPON_INFO_FIND,
        g::OUTFIT_LOOKUP,
        g::PED_COMPONENT_71,
        g::PED_INTO_VEHICLE,
        g::PHYSICS_COMPONENT,
        g::PHYSICS_SET_VELOCITY,
        g::CVEHICLE_SET_HEADING,
        g::ENTITY_SET_HEADING,
        g::VEHICLE_SET_POSITION,
        g::ENTITY_SCRIPT_OWNER,
        g::VEHICLE_DELETE,
        g::VEHICLE_NONRANDOM_OCCUPANT,
        g::PHYS_WAKE,
        g::WORLD_ADD,
        g::VEHICLE_FROM_ID,
        g::CREATE_VEHICLE_FROM_PARAMS,
        g::VEH_PARAMS_CTOR,
        g::WORLD_REGISTER_NEW_ENTITY,
        g::GAME_FREE,
        g::VEH_PARAMS_RELEASE,
        g::VEH_PARAMS_SUB_DTOR,
        g::TIME_SCALE_SET,
        g::ENTITY_HEALTH_AND_MAX,
        g::ENTITY_TO_SCRIPT_HANDLE,
        g::SCRIPT_HANDLE_TO_ENTITY,
        g::OUTFIT_REQUEST,
        g::ENTITY_SET_POSITION,
        g::LOCK_ENTER,
        g::LOCK_LEAVE,
        g::MEMORY_URL,
        g::GFX_CREATE_MOVIE,
        g::GAME_ALLOC,
        g::SF_MOVIE_VIEW_CTOR,
        g::UI_SCENE_CTOR,
        g::UI_SCENE_FIND,
        g::UI_SCENE_ADD,
        g::UI_SCENE_SET_VIEW,
        g::HASH32_NS,
        g::SCALEFORM_STORE_ADD_SLOT,
        g::SCALEFORM_STORE_ENTRY,
        g::MOVIE_COMPONENT_CTOR,
        g::MOVIE_DRAW_REGISTER,
        g::GFX_VALUE_RELEASE,
    ];
    let commands = [
        g::TASK_NAV_TO_COORD,
        g::OUTFIT_CREATE,
        g::OUTFIT_CAPTURE_PED,
        g::OUTFIT_REQUEST_ID,
        g::OUTFIT_REQUEST_IS_LOADED,
        g::PED_APPLY_OUTFIT_REQUEST,
        g::OUTFIT_RELEASE,
        g::OUTFIT_ADD_ITEM,
        g::TASK_LEAVE_VEHICLE,
        g::IS_AIM_CAM_ACTIVE,
        g::SET_CURRENT_PED_WEAPON,
        g::GET_AMMO_IN_PED_WEAPON,
        g::SET_PED_SHOOTS_AT_COORD,
    ];
    for site in sites
        .into_iter()
        .chain(commands.into_iter().flat_map(|c| [c.handler, c.id]))
    {
        let mut bytes = vec![0; site.bytes.len()];
        if !site.is_known()
            || !super::mem::read_into(base + site.rva as usize, &mut bytes)
            || (bytes != site.bytes && !translated_lock(base, site))
        {
            return Err(format!("mapped title differs at {}", site.name));
        }
    }
    // A85: map blips are optional; a mismatch only turns them off (see blips.rs).
    let _ = super::blips::validate(base);
    // Only the SDK's engine, command and UI routines are used. Those access
    // the title base directly. Rust allocations use the host DLL's allocator.
    let link = LINK.get_or_init(|| Link {
        game_base: base as u64,
        ..Link::unlinked()
    });
    unsafe {
        viper_rt::link::install(link);
    }
    WORLD.get_or_init(|| {
        Mutex::new(World {
            dead_scale_min: f32::INFINITY,
            self_kill_at: std::env::var("REVIVED_TEST_SELF_KILL_AT").ok().and_then(|v| v.parse().ok()),
            test_car: std::env::var("REVIVED_TEST_SPAWN_CAR").ok().and_then(|v| {
                // "model_hex32,x,y,z,heading,at_seconds" (runner tests only)
                let f: Vec<&str> = v.split(',').map(str::trim).collect();
                let n = |i: usize| f.get(i).and_then(|x| x.parse::<f32>().ok());
                Some((u32::from_str_radix(f.first()?.trim_start_matches("0x"), 16).ok()?, Vec3::new(n(1)?, n(2)?, n(3)?), n(4)?, n(5)?))
            }),
            paint: paint::PaintProbe::from_env(),
            test_suppress: std::env::var("REVIVED_TEST_SUPPRESS").is_ok_and(|v| v == "1"),
            test_ambient_echo: std::env::var("REVIVED_TEST_AMBIENT_ECHO").is_ok_and(|v| v == "1"),
            test_ambient_scan: std::env::var("REVIVED_TEST_AMBIENT_SCAN").is_ok_and(|v| v == "1"),
            test_damage_body: std::env::var("REVIVED_TEST_DAMAGE_BODY").ok().and_then(|v| {
                let (d, e) = v.split_once(',')?;
                Some((d.trim().parse().ok()?, e.trim().parse().ok()?))
            }),
            test_hit_self: std::env::var("REVIVED_TEST_HIT_SELF").ok().and_then(|v| {
                let (d, e) = v.split_once(',')?;
                Some((d.trim().parse().ok()?, e.trim().parse().ok()?))
            }),
            ..World::default()
        })
    });
    unsafe {
        hook::hook_entry(
            base + g::CHEAT_PROCESS_PAD_INPUT.rva as usize,
            &g::CHEAT_PROCESS_PAD_INPUT.bytes[..7],
            callback,
        )
    }
}

/// Larp rewrites the thread-local load in this function to its per-register
/// adapter. Verify the full untouched prefix, call site and target shape.
fn translated_lock(base: usize, site: viper_rt::layout::Site) -> bool {
    if site != g::LOCK_ENTER {
        return false;
    }
    let at = base + site.rva as usize;
    let mut code = [0; 27];
    let i = 18;
    if !super::mem::read_into(at, &mut code)
        || code[..i] != site.bytes[..i]
        || code[i] != 0xe8
        || code[i + 5..] != [0x0f, 0x1f, 0x40, 0]
    {
        return false;
    }
    let delta = i32::from_le_bytes(code[i + 1..i + 5].try_into().unwrap());
    let target = (at + i + 5).wrapping_add_signed(delta as isize);
    let mut thunk = [0; 17];
    super::mem::read_into(target, &mut thunk)
        && thunk[..12] == [0x65, 0x48, 0x8b, 4, 0x25, 0x58, 0, 0, 0, 0x48, 0x8d, 0x80]
        && thunk[16] == 0xc3
}

/// Death announcer on screen; `REVIVED_DEATH_ALERTS=0` turns it off.
fn death_alerts() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_DEATH_ALERTS").map_or(true, |v| v != "0"))
}

fn any_thread() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_ANY_THREAD").map_or(true, |v| v != "0"))
}

/// Why callbacks didn't tick: another thread than HOME, WORLD busy, DESIRED busy; and ticks run.
static SKIP_THREAD: AtomicU64 = AtomicU64::new(0);
static SKIP_WORLD: AtomicU64 = AtomicU64::new(0);
static SKIP_DESIRED: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn callback(_: *mut hook::Regs) {
    CALLS.fetch_add(1, Relaxed);
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    // The game runs this per-frame function on whichever worker is free: pinned to the first thread, the
    // world ticked on ~1 frame in 5 (a87-01: 80% skip_thread). Now it ticks on every call (a87-02: 36/s, car
    // error 0.2 m instead of 3 m, 233 s with no crash); the WORLD lock keeps one tick at a time.
    // REVIVED_ANY_THREAD=0 pins it to the first thread again.
    if HOME
        .compare_exchange(0, tid, Relaxed, Relaxed)
        .is_err_and(|v| v != tid)
        && !any_thread()
    {
        SKIP_THREAD.fetch_add(1, Relaxed);
        return;
    }
    let Ok(mut w) = WORLD.get().unwrap().try_lock() else {
        SKIP_WORLD.fetch_add(1, Relaxed);
        return;
    };
    let Ok(desired) = DESIRED.try_lock() else {
        SKIP_DESIRED.fetch_add(1, Relaxed);
        return;
    };
    TICKS.fetch_add(1, Relaxed);
    let mut peers = desired.clone();
    drop(desired);
    crumb("tick");
    w.tick(&mut peers);
    crumb("out");
}

struct Actor {
    ptr: usize,
    generation: u32,
    outfit: Option<(u32, Instant)>,
    /// A115: when the outfit request was applied to the ped. The outfit (and with it the request's assets)
    /// is released only [`OUTFIT_KEEP_S`] after that: released in the same tick, as it was until 0.0.63, a
    /// copy kept the items whose assets other peds already held and lost the rest (15 of 30, 29 of 39, 35 of
    /// 46 equipped instances in c93-53).
    outfit_applied: Option<Instant>,
    origin: Vec3,
    last_goal: Option<(Vec3, Instant)>,
    dressed: bool,
    /// Killed because its player died; replaced by a fresh body when the player respawns.
    killed: Option<Instant>,
    /// Wearing its player's own outfit (A77) rather than a copy of ours.
    own_outfit: bool,
    /// A78: the weapon this body shows, and one being given (hash, since).
    weapon_shown: u32,
    ammo_seen: Option<i32>,
    arming: Option<(u32, Instant)>,
    /// A79: the body's health as last read (and restored): a drop is damage done here.
    health_seen: Option<f32>,
    /// A78: face this heading until then (a shot just fired, or the player aims).
    aim: Option<(f32, Instant)>,
    /// A99: since when the body has been too far from its player; when it was last told to stand still.
    off_since: Option<Instant>,
    held: Option<Instant>,
    /// A102: since when the body's height is off; last height fix; pinned at the player's spot; flag edges.
    high_since: Option<Instant>,
    high_fixed: Option<Instant>,
    pinned: bool,
    was_jump: bool,
    was_climb: bool,
    /// A98: when the body's gun was last checked against what it should hold, and retries made.
    arm_check: Option<Instant>,
    arm_retries: u8,
    /// A105: the aim point and goal of the last aim task given.
    aim_at: Option<(Vec3, Vec3)>,
}

impl Actor {
    /// A117: a fresh actor for another ped (`ptr`), as `claim_ped` makes one: nothing of the old ped's outfit or
    /// tasks carries over.
    fn clone_for(&self, ptr: usize, generation: u32, at: Vec3) -> Actor {
        Actor {
            ptr,
            generation,
            outfit: None,
            outfit_applied: None,
            origin: at,
            last_goal: None,
            off_since: None,
            high_since: Some(Instant::now() - Duration::from_secs(30)),
            high_fixed: None,
            pinned: false,
            was_jump: false,
            was_climb: false,
            arm_check: None,
            arm_retries: 0,
            aim_at: None,
            held: None,
            dressed: true,
            killed: None,
            own_outfit: false,
            weapon_shown: 0,
            arming: None,
            ammo_seen: None,
            health_seen: None,
            aim: None,
        }
    }
    fn live(&self) -> bool {
        self.ptr != engine::local_ped()
            && engine::Pool::Peds.slot_of(self.ptr) == Some(self.generation)
    }
    fn release_outfit(&mut self) {
        self.outfit_applied = None;
        if let Some((h, _)) = self.outfit.take() {
            unsafe {
                cmd::call(&g::OUTFIT_RELEASE, Args::new().u32(h), 0);
            }
        }
    }
    fn stream(&mut self, local: usize) {
        unsafe {
            let h = cmd::call(&g::OUTFIT_CREATE, &Args::new(), 1).u32();
            if h & 0xffff == 0xffff {
                return;
            }
            self.outfit = Some((h, Instant::now()));
            let capture = cmd::call(
                &g::OUTFIT_CAPTURE_PED,
                Args::new()
                    .handle(Handle(engine::script_handle(local)))
                    .u32(h),
                1,
            )
            .bool();
            if !capture || !engine::outfit_request(h) {
                self.release_outfit()
            }
        }
    }
    /// A77: builds an outfit from the remote player's items and starts streaming it in.
    fn stream_items(&mut self, items: &[[u32; 2]]) {
        self.release_outfit();
        unsafe {
            let h = cmd::call(&g::OUTFIT_CREATE, &Args::new(), 1).u32();
            if h & 0xffff == 0xffff {
                return;
            }
            self.outfit = Some((h, Instant::now()));
            // A115: the list goes into the outfit as it is, the way the title's capture of a ped fills one.
            // The script command OUTFIT_ADD_ITEM refuses every item that has an owner-specific variant entry
            // unless that owner is on a short list the title keeps for its two lead characters (fn 0x1D8E120:
            // c93-48 counted 324 refusals; a copy got 13 of its original's 33 items).
            let (items, scale, refs) = outfit_unpack(items);
            outfit_allow(items);
            if !outfit_fill(h, items) {
                for [hash, variant] in items {
                    if !cmd::call(&g::OUTFIT_ADD_ITEM, Args::new().u32(h).u64(*hash as u64 | (*variant as u64) << 32), 1).bool() {
                        OUTFIT_ADD_REFUSED.fetch_add(1, Relaxed);
                    }
                }
            }
            // A115: the outfit assets the original was dressed from (its body and base clothes), as the
            // title's own capture records them.
            if !refs.is_empty() {
                // Mode 3 of `body_ref_mode`: only references whose asset is loaded here.
                let loaded: Vec<[u32; 3]> = BODY_REFS_LOADED.lock().map(|l| refs.iter().copied().filter(|r| l.contains(r)).collect()).unwrap_or_default();
                if body_ref_mode() == 3 && !loaded.is_empty() {
                    FORCE_REFS.store(true, Relaxed);
                    outfit_set_refs(h, scale, &loaded);
                    FORCE_REFS.store(false, Relaxed);
                } else {
                    outfit_set_refs(h, scale, &refs);
                }
            }
            if !engine::outfit_request(h) {
                self.release_outfit()
            }
        }
    }
    fn dress(&mut self) {
        let Some((h, at)) = self.outfit else { return };
        if let Some(t) = self.outfit_applied {
            if t.elapsed() > Duration::from_secs(OUTFIT_KEEP_S) {
                self.release_outfit();
            }
            return;
        }
        if at.elapsed() > Duration::from_secs(10) {
            self.release_outfit();
            return;
        }
        unsafe {
            let req = cmd::call(&g::OUTFIT_REQUEST_ID, Args::new().u32(h), 2);
            let (lo, hi) = (req.0[0], req.0[1] & 0xffff_ffff);
            if cmd::call(&g::OUTFIT_REQUEST_IS_LOADED, Args::new().u64(lo).u64(hi), 1).bool() {
                self.dressed = cmd::call(
                    &g::PED_APPLY_OUTFIT_REQUEST,
                    Args::new()
                        .handle(Handle(engine::script_handle(self.ptr)))
                        .u64(lo)
                        .u64(hi)
                        .bool(false),
                    1,
                )
                .bool();
                self.outfit_applied = Some(Instant::now());
            }
        }
    }
}

#[derive(Default)]
struct RoadProbe {
    started: Option<Instant>,
    last_sample: Option<Instant>,
    phase: u8,
    first_pool_phase: BTreeMap<u32, u8>,
    seen_moving_nearby: BTreeSet<u32>,
    new_pool_ids: u32,
    new_moving: u32,
    new_moving_from_this_phase: u32,
    registry_change: Option<(u32, u32)>,
}

/// Xbox 1.0.2.1 ambient-road suppression registry size. Read-only telemetry.
fn road_registry_count() -> u32 {
    unsafe { super::mem::read(viper_rt::link::game_addr(0x07f4_ac7c)) }
}

#[derive(Default)]
struct World {
    actors: BTreeMap<u8, Actor>,
    labels: BTreeSet<u8>,
    retry: BTreeMap<u8, Instant>,
    movie: Option<Movie>,
    ui_retry: Option<Instant>,
    extent: Option<[f32; 2]>,
    retiring: Vec<(usize, u32)>,
    retired: u64,
    furthest: f32,
    created: u64,
    removed: u64,
    drives: u64,
    tags: u64,
    alerts_shown: u64,
    deaths: u64,
    respawns: u64,
    models: Models,
    outfit_read: Option<Instant>,
    near_read: Option<Instant>,
    near_cars: String,
    /// Bodies dressed in their player's own outfit (A77).
    own_outfits: u64,
    /// Remote players' vehicles (A70), by the id of the player who brought them.
    cars: BTreeMap<u8, Car>,
    cars_made: u64,
    /// A78: weapons drawn on bodies, and weapon hashes this game doesn't know as items.
    weapons_drawn: u64,
    weapons_unknown: u64,
    /// B103/A78: shots we fired (sent) and other players' shots played on their bodies.
    shots_sent: u64,
    /// Death announcer: last known DEAD state per player, who we last hit (and when), who last hit us,
    /// whether we were dead last tick, and announcements made.
    peer_dead: BTreeMap<u8, bool>,
    hit_on: BTreeMap<u8, Instant>,
    hit_by: Option<(u8, Instant)>,
    local_was_dead: bool,
    deaths_announced: u64,
    last_death_msg: String,
    /// REVIVED_TEST_HIT_SELF "damage,every_s" (runner tests only): fake remote hits on us.
    test_hit_self: Option<(u16, f32)>,
    test_hit_last: Option<Instant>,
    /// REVIVED_TEST_DAMAGE_BODY "damage,every_s" (runner tests only): as if our shot hurt a body.
    test_damage_body: Option<(f32, f32)>,
    test_damage_last: Option<Instant>,
    /// A79: when the local player last fired (ammo drop), hits sent / received, damage taken.
    last_local_shot: Option<Instant>,
    hits_sent: u64,
    /// A78: zero-damage bullets fired for remote shots.
    shots_bullet: u64,
    /// A78: ticks a body was turned to its aim heading.
    aim_faced: u64,
    hits_ignored: u64,
    hits_taken: u64,
    damage_taken: u64,
    shots_played: u64,
    shots_fired_real: u64,
    gunner_ammo: i32,
    last_ammo: Option<(u32, i32)>,
    /// Natives by hash (A70 car control), indexed once.
    natives: Option<std::collections::HashMap<u64, usize>>,
    /// Worst per-tick car error (m) and heading snaps in this 5 s window (A70 smoothness).
    car_err_max: f32,
    heading_snaps: u64,
    /// Remote players' cars that already existed on this PC and were used instead of a spawn.
    cars_adopted: u64,
    /// When each player's vehicle entry was first seen (before a spawn we wait for theirs to stream).
    entry_wait: BTreeMap<u8, Instant>,
    /// Occupancy transitions observed (ped_vehicle == the car), and seat calls made (A70).
    seated: u64,
    unseated: u64,
    car_warps: u64,
    /// Bodies the game reports out of the car after an exit (A70).
    exits_clean: u64,
    /// Players getting out: (their car, since).
    leaving: BTreeMap<u8, (usize, Instant)>,
    /// Cars players left behind (still in the world); reused if someone gets back into one.
    parked: Vec<Car>,
    /// Players who left their vehicle (the body was put beside it, the car removed).
    exits: u64,
    seat_attempts: u64,
    /// Last vehicle probe line (A70).
    car_probe: String,
    /// Bodies created with the remote player's own model (A77).
    remote_models: u64,
    /// Ticks while dead where normal time was kept / where the game's time warp blocked it.
    time_kept: u64,
    time_blocked: u64,
    dead_since: Option<Instant>,
    /// Ticks and seconds of the last local death: ticks/s against the alive rate shows slow motion.
    dead_ticks: u64,
    dead_secs: f32,
    /// Lowest game time scale seen at the start of a dead tick (before we reset it); 1.0 = no slow motion.
    dead_scale_min: f32,
    world_since: Option<Instant>,
    wanted_probe_step: usize,
    road_probe: RoadProbe,
    /// REVIVED_TEST_SELF_KILL_AT (seconds), runner tests only.
    self_kill_at: Option<f32>,
    /// REVIVED_TEST_SPAWN_CAR: a car this player spawns (like a menu spawn) for a bot to get into.
    test_car: Option<(u32, Vec3, f32, f32)>,
    test_cars: Vec<Car>,
    /// death_state of the last killed body, read 1 s after the kill (0 alive .. 5 dying).
    last_death_state: Option<u8>,
    last_alert: Option<Instant>,
    detail: String,
    menu: super::menu::Menu,
    /// A137: the trainer behind the F8 menu, and PvP on other players' bodies.
    trainer: trainer::Trainer,
    /// MyVived (Phase 2): sandboxed client Luau plugin host, HTTP resource sync and built-in ClientActions.
    plugin_rt: plugin_bridge::PluginRuntime,
    menu_text: String,
    /// A143: what `root.menu2` shows now (head, rows).
    panel_shown: (String, String),
    /// A85: remote players' blips on the minimap and pause map.
    blips: super::blips::Blips,
    /// A85: the session bar's last text (sent to the movie when it changes).
    session_shown: String,
    /// A80: suppressing our own population (another player hosts it), ticks spent so, and whether the
    /// persistent multipliers are currently zeroed.
    suppress_ticks: u64,
    suppressed: bool,
    clear_last: Option<Instant>,
    traffic_cleared: u64,
    walkers_cleared: u64,
    /// A117 (0.0.86): own peds we asked the game to delete: ptr -> (pool generation, when). Still there a second
    /// later = the game keeps it (store staff a script owns): it is skipped from then on instead of taking one of
    /// the 8 deletions of every half second again and again ("two clerks" for ~33 s, c93-106).
    delete_tried: BTreeMap<usize, (u32, Instant)>,
    /// A135: when each copy was last turned to a player it tells off.
    amb_confront_at: BTreeMap<u16, Instant>,
    /// 0.0.89: own peds hidden near us (until deleted).
    own_hidden: BTreeSet<usize>,
    /// P4.7 (0.0.90): our own peds standing on the spot of a copy of the same model (store staff), kept hidden
    /// instead of deleted: copy key -> (ped, pool generation). If we take the area over to rob the store, they
    /// come back and the copies go, so our store's own script runs the hold-up for our player.
    shadow: BTreeMap<u16, (usize, u32)>,
    /// P4.7 (0.0.90): when we last asked to take the area over (AmbientKill how 4).
    rob_sent: Option<Instant>,
    /// P4.7 (0.0.90): copies that are our own peds, taken over when we stopped hosting (A118 claim).
    claimed_keys: BTreeSet<u16>,
    /// Shadows seen away from their copy's spot (counted once each).
    strayed: BTreeSet<usize>,
    /// 0.0.88: when the rogue-copy check last ran.
    rogue_at: Option<Instant>,
    /// P4.7: copies we told the host we threaten, and when.
    threat_sent: BTreeMap<u16, Instant>,
    /// A117: own peds the game would not delete: ptr -> generation.
    undeletable: BTreeMap<usize, u32>,
    /// A117: of those, the ones hidden because a copy of the host's stands on their spot.
    staff_hidden: BTreeSet<usize>,
    /// REVIVED_TEST_SUPPRESS=1 (runner tests only): suppress as if another player hosted.
    test_suppress: bool,
    /// A80 receiver: the host's traffic cars here, by key (car, the newest state, when last relayed).
    amb_cars: BTreeMap<u16, (Car, revived_proto::AmbientEntity, Instant)>,
    amb_made: u64,
    amb_gone: u64,
    amb_warps: u64,
    /// A101 receiver: the host's parked cars here, by key (car or our own matching car, newest state, last relayed).
    amb_parked: BTreeMap<u16, (Car, revived_proto::AmbientEntity, Instant)>,
    park_made: u64,
    park_adopted: u64,
    park_cleared: u64,
    park_gone: u64,
    park_clear_last: Option<Instant>,
    park_made_last: Option<Instant>,
    /// A101 host: where the next report's window of parked cars starts.
    park_cursor: usize,
    amb_made_last: Option<Instant>,
    /// A95: cars removed from the spot where a player's car was about to be made.
    spot_cleared: u64,
    /// A101: vehicles the local player has been in (never cleared as "our own parked cars").
    local_cars: Vec<usize>,
    /// A80 receiver, peds (REVIVED_AMBIENT_PEDS=1, off by default: no outfit on the wire yet): by key
    /// (ped, pool generation, newest state, when last relayed, last nav order).
    amb_peds: BTreeMap<u16, (Actor, revived_proto::AmbientEntity, Instant, Option<Instant>)>,
    /// A109: the scenario type each ped copy was last put in (by the host's key).
    amb_ped_scn: BTreeMap<u16, u32>,
    /// A110: copies whose death here was reported to the host.
    amb_ped_kill_sent: BTreeSet<u16>,
    /// A114: vehicle part states: when last run, the host's round-robin place, what we sent (by key; 0 = the
    /// car we sit in), what others want (player id or 0, key), and what each of our copies has had applied.
    veh_status_at: Option<Instant>,
    veh_status_cursor: usize,
    /// The tester, 18:01: "opened trunk on host side, client did not see it". The car we last sat in, as (ptr,
    /// pool slot): its doors (trunk = door 5), tyres and windows keep going out as our car (key 0) while we
    /// stand within 30 m of it; and the car whose state key 0 last described.
    veh_last_mine: Option<(usize, u32)>,
    veh_status0_car: Option<usize>,
    /// Per player, the car copy they last got out of (now in `parked`): their key 0 states apply to it.
    parked_of: BTreeMap<u8, usize>,
    /// 0.0.85: a standing player's car copy: the smallest gap to its spot so far and since when (blocked = no
    /// closer for 1.5 s).
    car_stuck: BTreeMap<usize, (f32, Instant)>,
    veh_status_sent: BTreeMap<u16, ([u8; 6], Instant)>,
    veh_status_want: BTreeMap<(u8, u16), [u8; 6]>,
    veh_status_have: BTreeMap<usize, [u8; 6]>,
    /// A116: shots played this tick (body, where), and the NPCs sent running (entity id, when).
    scares: Vec<(usize, Vec3)>,
    /// A116: remote players' bodies that aim a gun right now (body, where, heading).
    aim_scares: Vec<(usize, Vec3, f32)>,
    scared: BTreeMap<u32, Instant>,
    /// A113: when the title's weather was last read.
    weather_read: Option<Instant>,
    /// A111: the local player's last position (jolt meter) and the last jolt counted.
    jolt_last: Option<(Vec3, Instant)>,
    jolt_at: Option<Instant>,
    /// A110 (host): kills and knock-outs waiting for the ped to have the component they need.
    amb_kill_wait: Vec<(u16, u8, Instant)>,
    /// A119 (host): hits applied and to be checked: key, health before, damage, when.
    amb_hit_check: Vec<(u16, f32, f32, Instant)>,
    amb_kill_shot: BTreeMap<u16, Instant>,
    /// A123: the hand-played session recorder.
    pub(super) rec: record::Recorder,
    /// A123: broken / looted world objects shared between players.
    pub(super) objs: objects::ObjSync,
    /// A119 (follower): per copy, its health as last read, and damage we did not yet report (with since when).
    amb_copy_health: BTreeMap<u16, f32>,
    amb_copy_hurt: BTreeMap<u16, (f32, Instant)>,
    /// Test (`hurtcopy N`): take N health off the nearest copy as if our shot had.
    pub(super) test_hurt_copy: f32,
    /// A116 host: our armed NPCs (by key) and the law peds near players, as of the last look; when we last
    /// looked; other players' wanted levels (level, when heard); our own as last sent.
    npc_combat: BTreeMap<u16, NpcCombat>,
    law_peds: Vec<usize>,
    npc_combat_at: Option<Instant>,
    wanted: BTreeMap<u8, (u8, Instant)>,
    wanted_sent: Option<(u8, Instant)>,
    /// B121: "no weapon any more" (key) and "wanted level 0" are said a second time a second later: the server
    /// may drop an event over its rate limit and nothing else repeats a 0.
    combat_gone: Vec<(u16, Instant)>,
    wanted_zero_again: Option<Instant>,
    wanted_at: Option<Instant>,
    /// A116: the title's maximum wanted level before we set it to 0 (while the host we follow is wanted).
    wanted_capped: Option<i32>,
    law_sent_at: Option<Instant>,
    /// A116 host: police peds (entity id) we sent after a player's body, which player and when.
    law_tasked: BTreeMap<u32, (u8, Instant)>,
    /// A116 follower: what the host says its armed peds do (weapon, target player, flags, shots), by key, and
    /// the shot count we have played for each.
    amb_combat: BTreeMap<u16, (u32, u8, u8, u8)>,
    amb_combat_shots: BTreeMap<u16, u8>,
    /// Test (`copyfire N`): shots to play on every armed copy in the next pass.
    pub(super) test_copy_fire: u8,
    /// A114: the look (preset hash) each of the host's vehicles has there, by key; each player's car's, by
    /// player id; and what we tried on our copies (car, preset, when, tries).
    veh_preset_want: BTreeMap<u16, u32>,
    car_preset_want: BTreeMap<u8, u32>,
    veh_preset_tried: BTreeMap<usize, (u32, Instant, u8)>,
    /// A114: the parts fitted to vehicles. Sent: per key (0 = the car we sit in), a fold of the list and when.
    /// Wanted: per (player id or 0 for the host's ambient vehicle, key), the sorted item hashes. Tried: per
    /// copy, the fold we last worked towards, when, and how often.
    veh_look_sent: BTreeMap<u16, (u32, Instant)>,
    veh_look_want: BTreeMap<(u8, u16), Vec<u32>>,
    veh_look_tried: BTreeMap<usize, (u32, Instant, u8)>,
    veh_preset_at: Option<Instant>,
    /// A118 (area hosting): the ambient host as of the last tick (`AMBIENT_HOST`'s value), and the copies of
    /// another host's NPCs and cars this game took over as its own when it became the host of its area. They
    /// are real entities to everything else from then on (reported, cleared when another player hosts again);
    /// kept here only to free what was made for them and to remove them once the player is far away.
    amb_host_prev: u32,
    /// A118: we hosted and now follow another player here (it took the area over, e.g. because it is wanted):
    /// until this time our own NPCs and cars stay, and each one that matches an entity the new host reports
    /// (same model, within 3 m / 4 m) becomes our copy of it instead of being removed and made again.
    claim_until: Option<Instant>,
    /// A118: per new host's ped key, our own simplified ped it replaces (pointer, pool generation, since).
    amb_swap: BTreeMap<u16, (usize, u32, Instant)>,
    swap_candidate: Option<(usize, u32)>,
    handed_peds: Vec<Actor>,
    handed_cars: Vec<Car>,
    /// A110: copies whose going down here was reported to the host, and when we knocked a copy out for it.
    amb_ped_down_sent: BTreeSet<u16>,
    amb_ped_ko: BTreeMap<u16, Instant>,
    /// A123: copies we gave the cower task (their original cowers), and when.
    amb_ped_cower: BTreeMap<u16, Instant>,
    /// Copies the intimidated task was given to and that did not have it at the next look: how many times.
    amb_ped_intim_miss: BTreeMap<u16, u8>,
    /// Test only (`reactcopy`): act flags a copy is treated as having on top of what its host reports.
    pub(super) test_act: BTreeMap<u16, u8>,
    /// A80 host: ped keys whose outfit went out already (cleared on a host change).
    amb_outfit_sent: BTreeSet<u16>,
    /// A115 (host): per reported ped, the fold of its outfit as last read, when, and when it was first read.
    amb_outfit_state: BTreeMap<u16, (u32, Instant, Instant)>,
    /// A115 (follower): per copy, the fold of the list it was last dressed from.
    amb_outfit_worn: BTreeMap<u16, u32>,
    /// A115 (follower): per copy, the outfit asset reference being streamed for it, since when, and its
    /// state (0 streaming, 1 applied, 2 given up).
    pub(super) amb_preset: BTreeMap<u16, ([u32; 3], Instant, u8)>,
    /// A123: per remote player, the fold of the outfit list its body was last dressed from (a change is
    /// dressed anew on the same body), and its extra outfit asset (the stash bag): (ref, since, 0 streaming /
    /// 1 applied / 2 gave up).
    pub(super) body_worn: BTreeMap<u8, u32>,
    pub(super) body_extra: BTreeMap<u8, ([u32; 3], Instant, u8)>,
    amb_outfits_dressed: u64,
    /// A80: ped copies sitting in a driven car copy right now.
    amb_drivers: u64,
    amb_driver_note: String,
    /// A80 host: (kind, key) of the last report, for stickiness.
    amb_last_keys: BTreeSet<(u8, u16)>,
    amb_peds_made: u64,
    amb_ped_in: Vec<revived_proto::AmbientEntity>,
    amb_outfit_last: Option<Instant>,
    amb_outfit_note: String,
    amb_err_max: f32,
    /// REVIVED_TEST_AMBIENT_ECHO=1 (runner tests only): feed our own traffic scan back in, as if a host
    /// had sent it, so copies follow the real cars (offset 6 m to the side).
    test_ambient_echo: bool,
    /// A80: host reports made / entities in them, and what the last scan saw.
    ambient_reports: u64,
    ambient_reported: u64,
    ambient_seen: String,
    /// A100: when the title's clock was last compared with the server's.
    clock_checked: Option<Instant>,
    /// REVIVED_TEST_AMBIENT_SCAN=1 (runner tests only): scan every 5 s without a session.
    test_ambient_scan: bool,
    ambient_scan_last: Option<Instant>,
    ambient_echo_last: Option<Instant>,
    /// A86: paint discovery probe (REVIVED_PAINT_PROBE, off by default).
    paint: paint::PaintProbe,
    /// A92: grey-area probes (REVIVED_GREY, off by default).
    grey: grey::Grey,
    /// A93: command-file test driver (REVIVED_CMD_FILE, runner jobs only).
    cmd: cmd_file::Cmd,
}

impl World {
    /// Runner-only A/B/A comparison. Never deletes entities or changes density.
    fn probe_ambient_road(&mut self, local: usize, interactive: bool) {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("REVIVED_TEST_AMBIENT_ROAD").as_deref() == Ok("1")) {
            return;
        }
        if self.road_probe.started.is_none() && interactive {
            self.road_probe.started = Some(Instant::now());
        }
        let Some(started) = self.road_probe.started else { return };
        if self.road_probe.last_sample.is_some_and(|last| last.elapsed() < Duration::from_secs(2)) {
            return;
        }
        let initial = self.road_probe.last_sample.replace(Instant::now()).is_none();
        let seconds = started.elapsed().as_secs();
        let phase = if seconds < 35 { 0 } else if seconds < 75 { 1 } else { 2 };
        if phase != self.road_probe.phase {
            let (Some(disable), Some(enable)) = (
                self.native(0x577DA37A39233D5C),
                self.native(0x1ADD715E436F420B),
            ) else {
                if self.menu.log.is_none() {
                    self.menu.log = Some("road probe: missing population handler".into());
                }
                return;
            };
            let before = road_registry_count();
            unsafe {
                if phase == 1 {
                    cmd::invoke(disable, Args::new().bool(true).bool(true), 0);
                } else {
                    cmd::invoke(enable, &Args::new(), 0);
                }
            }
            self.road_probe.phase = phase;
            self.road_probe.new_pool_ids = 0;
            self.road_probe.new_moving = 0;
            self.road_probe.new_moving_from_this_phase = 0;
            self.road_probe.registry_change = Some((before, road_registry_count()));
        }
        let center = unsafe { engine::position(local) };
        let mut moving = 0;
        let cars = engine::Pool::Vehicles.live();
        let pool_size = cars.len();
        for car in cars {
            let key = unsafe { engine::entity_id(car) };
            if key == 0 {
                continue;
            }
            let first_phase = match self.road_probe.first_pool_phase.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    self.road_probe.new_pool_ids += u32::from(!initial);
                    *entry.insert(phase)
                }
            };
            let position = unsafe { engine::position(car) };
            if position.distance(center) <= 150.0
                && unsafe { engine::velocity(car) }.is_some_and(|v| v.x * v.x + v.y * v.y + v.z * v.z >= 1.0)
            {
                moving += 1;
                if self.road_probe.seen_moving_nearby.insert(key) && !initial {
                    self.road_probe.new_moving += 1;
                    self.road_probe.new_moving_from_this_phase += u32::from(first_phase == phase);
                }
            }
        }
        if self.menu.log.is_none() {
            self.menu.log = Some(format!(
                "road probe: t={seconds}s phase={phase} pool={pool_size} first_pool={} moving={moving} first_moving={} moving_from_phase_pool={} registry={} transition={:?}",
                self.road_probe.new_pool_ids,
                self.road_probe.new_moving,
                self.road_probe.new_moving_from_this_phase,
                road_registry_count(),
                self.road_probe.registry_change,
            ));
        }
    }

    /// Offline runner only. Compare native readback with the game's star display.
    fn probe_wanted(&mut self, local: usize, since: Option<Instant>) {
        const GET: u64 = 0xF6740262543ACD06;
        const SET: u64 = 0x88C97E5E37D82C5F;
        const CLEAR: u64 = 0x6D738559B1B46693;
        const SCORE: u64 = 0xB7E09B7422A029FE;
        const INCIDENT: u64 = 0xEA75345552BFE39C;
        const WITNESSES: u64 = 0xD7790B74961E7E88;
        static MODE: OnceLock<u8> = OnceLock::new();
        let mode = *MODE.get_or_init(|| match std::env::var("REVIVED_TEST_WANTED").as_deref() {
            Ok("1") => 1,
            Ok("engine") => 2,
            Ok("law") => 3,
            _ => 0,
        });
        let times = [
            8, 12, 13, 15, 20, 25, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 42, 45, 50, 60,
        ];
        let step = self.wanted_probe_step;
        let Some(elapsed) = since.map(|since| since.elapsed()) else { return };
        if mode == 0
            || self.menu.log.is_some()
            || !times.get(step).is_some_and(|&t| elapsed.as_secs() >= t)
        {
            return;
        }
        self.wanted_probe_step += 1;
        let (Some(get), Some(set), Some(clear)) = (self.native(GET), self.native(SET), self.native(CLEAR)) else {
            self.menu.log = Some("wanted probe: one or more handlers missing".into());
            self.wanted_probe_step = times.len();
            return;
        };
        let law = (mode == 3).then(|| (self.native(SCORE), self.native(INCIDENT), self.native(WITNESSES)));
        unsafe {
            let handle = Handle(engine::script_handle(local));
            let action = if times[step] == 12 {
                cmd::invoke(set, Args::new().handle(handle).u32(2), 0);
                "raise"
            } else if times[step] == 30 && mode == 2 {
                engine::set_wanted_level(local, 0);
                "engine-zero"
            } else if times[step] == 30 {
                cmd::invoke(clear, Args::new().handle(handle), 0);
                "clear"
            } else {
                "sample"
            };
            let level = cmd::invoke(get, Args::new().handle(handle), 1).i32();
            let component = engine::wanted_level(local);
            let mut message = format!(
                "wanted probe: at={:.3}s action={action} stars={level} component={component}",
                elapsed.as_secs_f64()
            );
            if let Some((Some(score), Some(incident), Some(witnesses))) = law {
                let score = cmd::invoke(score, Args::new().handle(handle), 1).i32();
                let witnesses = cmd::invoke(witnesses, Args::new().handle(handle), 1).bool();
                // Local player index 0. Log both polarities of the undocumented final filter.
                let incident = [false, true].map(|filter| cmd::invoke(
                    incident, Args::new().handle(handle).u32(0).bool(filter), 1,
                ).bool());
                message.push_str(&format!(" score={score} witnesses={witnesses} incident={incident:?}"));
            } else if law.is_some() {
                message.push_str(" law_query=missing_handler");
            }
            self.menu.log = Some(message);
        }
    }

    /// A game native's handler by hash (indexed once from the running image, ~50 ms).
    fn native(&mut self, hash: u64) -> Option<usize> {
        let map = self.natives.get_or_insert_with(|| unsafe {
            cmd::index_running_game().into_iter().map(|(h, rva)| (h, viper_rt::link::game_addr(rva))).collect()
        });
        map.get(&hash).copied()
    }

    /// A125, 0.0.83: puts a body in a passenger seat of `car` as the seat was sent. `vehicle::seat_of` sends 0 for the
    /// driver and the seat's slot + 1 for anyone else (the driver is slot 0), so the slot is `seat - 1` and the
    /// script's seat number (-1 = driver, 0 = front passenger) is `seat - 2`. Before 0.0.83 the slot was taken to be
    /// `seat` itself: a front passenger went to slot 2, a back seat or no seat at all in a two-seat car, and the
    /// game closed a second later (tester 2026-12-09, split screen: game 2 closed when game 1 got into his car).
    /// The seat has to exist and be free (we may be sitting in it); else the first free passenger seat; else none.
    fn seat_passenger(&mut self, body: usize, car: usize, seat: u8) -> bool {
        let natives = (self.native(N_IS_VEHICLE_SEAT_FREE), self.native(N_SET_PED_INTO_VEHICLE));
        seat_passenger_with(natives, body, car, seat)
    }

    /// A70: makes sure player `id`'s car exists (their model, else any loaded vehicle model), keeps
    /// the body in its seat, and moves the car to their transform with a matching velocity.
    fn drive_car(&mut self, id: u8, v: &revived_proto::VehicleState, body: usize, vel_hint: [f32; 3]) {
        let at = Vec3::new(v.pos[0] as f32, v.pos[1] as f32, v.pos[2] as f32);
        let heading = quat_heading(v.rot);
        if let Some(c) = v.colours {
            self.car_preset_want.insert(id, u32::from_le_bytes(c));
        }
        // A125 (the tester's three-player session: "it worked for a little but then those cars showed up"):
        // a passenger was only put in another player's car when that car was within 4 m of where the
        // passenger said they were. The driver's car here follows the driver's reports, the passenger's
        // position comes in its own reports, and at speed the two are more than 4 m apart: the passenger then
        // got a car of its own (after 1.5 s), and kept it. A passenger (seat != 0) now rides in the nearest
        // other player's car, or in ours, within 4 m plus 0.6 s of travel; a car of its own made before
        // that car arrived is given up once the body sits in the shared one.
        if v.seat != 0 && v.seat != 0xff {
            let speed = v.vel[0].hypot(v.vel[1]).min(70.0);
            let reach = 4.0 + speed * 0.6;
            let mine = unsafe { engine::ped_vehicle(engine::local_ped()) };
            let shared = self
                .cars
                .iter()
                .filter(|(k, c)| **k != id && c.live())
                .map(|(_, c)| c.ptr)
                .chain(mine)
                .map(|c| (unsafe { engine::position(c) }.distance(at), c))
                .filter(|(d, _)| *d < reach)
                .min_by(|a, b| a.0.total_cmp(&b.0));
            if let Some((_, ptr)) = shared {
                self.entry_wait.remove(&id);
                if unsafe { engine::ped_vehicle(body) } != Some(ptr) {
                    self.seat_passenger(body, ptr, v.seat);
                }
                // Its own car goes only once the body is out of it (deleting a car can take its occupant).
                if self.cars.get(&id).is_some_and(|c| c.ptr != ptr) && unsafe { engine::ped_vehicle(body) } == Some(ptr) {
                    if let Some(own) = self.cars.remove(&id) {
                        own.remove();
                        PASSENGER_CARS_DROPPED.fetch_add(1, Relaxed);
                    }
                }
                if !self.cars.contains_key(&id) {
                    PASSENGERS_SHARED.store(1, Relaxed);
                    return;
                }
            } else if !self.cars.contains_key(&id) {
                // Their driver's car isn't here yet: 3 s before they get one of their own.
                let since = *self.entry_wait.entry(id).or_insert_with(Instant::now);
                if since.elapsed() < Duration::from_secs(3) {
                    return;
                }
            }
        }
        let stale = self.cars.get(&id).is_some_and(|c| !c.live() || (v.model != 0 && c.model != v.model));
        if stale {
            if let Some(car) = self.cars.remove(&id) {
                car.remove();
            }
        }
        if !self.cars.contains_key(&id) {
            // Another player's car right there (a passenger): share it.
            let shared = self.cars.iter().find(|(_, c)| c.live() && unsafe { engine::position(c.ptr) }.distance(at) < 4.0).map(|(k, _)| *k);
            if let Some(owner) = shared {
                let ptr = self.cars[&owner].ptr;
                if unsafe { engine::ped_vehicle(body) } != Some(ptr) {
                    if v.seat == 0 {
                        unsafe { engine::seat_ped(body, ptr, 0) };
                    } else {
                        self.seat_passenger(body, ptr, v.seat);
                    }
                }
                return;
            }
            crumb("player-car");
            self.parked.retain(|c| c.live());
            // The car they got into is often here too (parked cars are placed the same on both PCs):
            // use it rather than spawning a second one under them. Same model, within 3.5 m, not ours.
            if v.model != 0 {
                let mine = unsafe { engine::ped_vehicle(engine::local_ped()) };
                let ours: Vec<usize> = self.cars.values().chain(self.parked.iter()).map(|c| c.ptr).collect();
                let found = engine::Pool::Vehicles
                    .live()
                    .into_iter()
                    .filter(|c| Some(*c) != mine && !ours.contains(c))
                    .filter(|c| unsafe { engine::model_of(*c) } as u32 == v.model)
                    .map(|c| (unsafe { engine::position(c) }.distance(at), c))
                    .filter(|(d, _)| *d < 3.5)
                    .min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((_, ptr)) = found {
                    // A101: if that was the host's parked car here, it's this player's car from now on.
                    self.amb_parked.retain(|_, (c, _, _)| c.ptr != ptr);
                    // Parked cars' physics sleep: wake it like a spawned one (awake=false), so the
                    // velocity we set takes (a70-08: stop-start movement).
                    self.cars.insert(id, Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: None, finished: false, ptr, model: v.model, params: None, born: Instant::now(), awake: false, seated: false, adopted: true, started: false, last_heading: None });
                    self.entry_wait.remove(&id);
                    self.cars_adopted += 1;
                    return;
                }
            }
            // Their car may not have streamed in here yet (just after a load): give it 1.5 s to
            // appear before spawning one, so we don't end up with two cars in one spot (a70-08).
            if v.model != 0 {
                let since = *self.entry_wait.entry(id).or_insert_with(Instant::now);
                if since.elapsed() < Duration::from_millis(1500) {
                    return;
                }
            }
            if let Some(i) = self.parked.iter().position(|c| unsafe { engine::position(c.ptr) }.distance(at) < 4.0) {
                let car = self.parked.swap_remove(i);
                self.cars.insert(id, car);
                return;
            }
            // Never make their car inside ours or on top of us (both players load the same save at the same
            // spot): wait until one of the two has moved.
            {
                let local = engine::local_ped();
                let mine = unsafe { engine::ped_vehicle(local) };
                let near_me = unsafe { engine::position(local) }.distance(at) < 3.0 || mine.is_some_and(|c| unsafe { engine::position(c) }.distance(at) < 3.5);
                if near_me {
                    return;
                }
            }
            let Some(model_id) = self.models.vehicle(v.model, id, at) else { return };
            // A95: nothing of ours may stand where their car goes (c93-16: a parked car of this game was
            // tipped over by the copy made inside it). Empty, still cars within 3 m of the spot go first.
            {
                let mine = unsafe { engine::ped_vehicle(engine::local_ped()) };
                let keep: Vec<usize> = self.cars.values().chain(self.parked.iter()).map(|c| c.ptr).chain(self.local_cars.iter().copied()).chain(mine).collect();
                let peds = engine::Pool::Peds.live();
                for c in engine::Pool::Vehicles.live() {
                    if keep.contains(&c) || unsafe { engine::position(c) }.distance(at) > 3.0 {
                        continue;
                    }
                    if peds.iter().any(|p| unsafe { engine::ped_vehicle(*p) } == Some(c)) {
                        continue;
                    }
                    self.amb_parked.retain(|_, (k, _, _)| k.ptr != c);
                    self.amb_cars.retain(|_, (k, _, _)| k.ptr != c);
                    unsafe { engine::delete_vehicle(c) };
                    self.spot_cleared += 1;
                }
            }
            let Some((ptr, params)) = veh_room().then(|| engine::create_vehicle(model_id, at, heading)).flatten() else {
                self.detail = "game refused vehicle".into();
                return;
            };
            let awake = unsafe { engine::add_entity_to_world_and_wake(ptr) };
            self.models.done(id);
            self.cars.insert(id, Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: None, finished: false, ptr, model: v.model, params, born: Instant::now(), awake, seated: false, adopted: false, started: false, last_heading: None });
            self.entry_wait.remove(&id);
            self.cars_made += 1;
        }
        let (n_engine, n_brake, n_spin) = (
            self.native(N_SET_VEHICLE_ENGINE_ON),
            self.native(N_SET_VEHICLE_HANDBRAKE),
            self.native(N_SET_ENTITY_ANGULAR_VELOCITY),
        );
        let (mut err_max, mut snaps) = (self.car_err_max, 0u64);
        let seat_natives = (self.native(N_IS_VEHICLE_SEAT_FREE), self.native(N_SET_PED_INTO_VEHICLE));
        let Some(car) = self.cars.get_mut(&id) else { return };
        if !car.live() {
            return;
        }
        unsafe {
            // The game finishes a new vehicle over its first frames: wake its physics until it takes,
            // and seat the body only once that's done (as VIper's own spawner does).
            if !car.settle() {
                return; // the world entity manager is still registering it
            }
            if !car.awake {
                car.awake = engine::add_entity_to_world_and_wake(car.ptr);
                if !car.awake && car.born.elapsed() < Duration::from_secs(3) {
                    return;
                }
            }
            if car.born.elapsed() < Duration::from_millis(500) {
                return;
            }
            // Occupancy as the game reports it, every tick (not the seat call's own answer).
            let inside = engine::ped_vehicle(body) == Some(car.ptr);
            if inside && !car.seated {
                self.seated += 1;
            } else if !inside && car.seated {
                self.unseated += 1;
            }
            car.seated = inside;
            if !inside {
                if v.seat == 0 || v.seat == 0xff {
                    engine::seat_ped(body, car.ptr, 0);
                } else {
                    seat_passenger_with(seat_natives, body, car.ptr, v.seat);
                }
                self.seat_attempts += 1;
            }
            let now = engine::position(car.ptr);
            self.car_probe = format!(
                "car#{id}: awake={} inside={} car_err={:.1}m body_to_car={:.1}m age={:.0}s",
                car.awake,
                inside,
                now.distance(at),
                engine::position(body).distance(now),
                car.born.elapsed().as_secs_f32()
            );
            // Far off (spawn, teleport, > 20 m): warp (a warp can throw the occupant out, so only then).
            let err = now.distance(at);
            if err > err_max {
                err_max = err;
            }
            if err > 20.0 {
                engine::set_entity_position(car.ptr, at, true);
                engine::set_entity_heading(car.ptr, heading);
                self.car_warps += 1;
            } else {
                if !car.started {
                    // Engine on and handbrake off once, so the game doesn't brake what we drive.
                    car.started = true;
                    let h = Handle(engine::script_handle(car.ptr));
                    if let Some(f) = n_engine {
                        cmd::invoke(f, Args::new().handle(h).bool(true).bool(true).bool(false), 0);
                    }
                    if let Some(f) = n_brake {
                        cmd::invoke(f, Args::new().handle(h).bool(false), 0);
                    }
                }
                // Their velocity, plus a correction that closes the gap over ~0.5 s.
                let base = if v.vel.iter().any(|c| c.abs() > 0.01) { v.vel } else { vel_hint };
                // A111: their car stands and ours stands on its spot: leave it to the game. A velocity and a
                // spin forced on a standing car every tick made it an unyielding object that shoved a player
                // who walked into it, climbed on it or opened its door.
                {
                    let their_speed = (base[0] * base[0] + base[1] * base[1] + base[2] * base[2]).sqrt();
                    let mut h = heading - engine::heading(car.ptr);
                    while h > std::f32::consts::PI { h -= std::f32::consts::TAU; }
                    while h < -std::f32::consts::PI { h += std::f32::consts::TAU; }
                    // 0.0.85 (tester 2026-12-09: "even though my car is still on the host it did burnouts and wiggled
                    // around on the clients screen"): c93-117 had the copy of a standing car 0.5-0.55 m off its spot
                    // for 30 s (both games load the same save, so the other player's own car stood in the way),
                    // just over the 0.5 m above, so it was pushed at 1 m/s into the obstacle every tick. A standing
                    // car now rests within 1.5 m, and also further off once it hasn't got closer for 1.5 s.
                    let standing = their_speed < 0.3 && h.abs() < 0.3;
                    let blocked = standing && {
                        let e = self.car_stuck.entry(car.ptr).or_insert((err, Instant::now()));
                        if err < e.0 - 0.1 {
                            *e = (err, Instant::now());
                        }
                        e.1.elapsed() >= Duration::from_millis(1500)
                    };
                    if !standing {
                        self.car_stuck.remove(&car.ptr);
                    }
                    if self.car_stuck.len() > 64 {
                        self.car_stuck.clear();
                    }
                    if (their_speed < 0.3 && err < 0.5 && h.abs() < 0.12) || (standing && (err < 1.5 || blocked)) {
                        if blocked {
                            CAR_BLOCKED_TICKS.fetch_add(1, Relaxed);
                        }
                        car.last_heading = Some((heading, Instant::now()));
                        CAR_REST_TICKS.fetch_add(1, Relaxed);
                        self.car_err_max = err_max;
                        car.params_cleanup();
                        return;
                    }
                }
                let mut vel = Vec3::new(
                    base[0] + (at.x - now.x) * 2.0,
                    base[1] + (at.y - now.y) * 2.0,
                    base[2] + (at.z - now.z).clamp(-2.0, 2.0),
                );
                // 0.0.85: their car stands: the copy creeps to its spot (at most 2 m/s), never a shove.
                let their_speed = (base[0] * base[0] + base[1] * base[1] + base[2] * base[2]).sqrt();
                let push = (vel.x * vel.x + vel.y * vel.y).sqrt();
                if their_speed < 0.3 && push > 2.0 {
                    vel = Vec3::new(vel.x * 2.0 / push, vel.y * 2.0 / push, vel.z);
                }
                engine::set_velocity(car.ptr, vel);
                // Turning: a yaw rate (their turn rate + closing the heading gap) instead of
                // setting the heading every tick, which jerks the car and can kill its speed.
                let cur = engine::heading(car.ptr);
                let mut herr = heading - cur;
                while herr > std::f32::consts::PI { herr -= std::f32::consts::TAU; }
                while herr < -std::f32::consts::PI { herr += std::f32::consts::TAU; }
                let turn = car.last_heading.map_or(0.0, |(h0, t0): (f32, Instant)| {
                    let mut d = heading - h0;
                    while d > std::f32::consts::PI { d -= std::f32::consts::TAU; }
                    while d < -std::f32::consts::PI { d += std::f32::consts::TAU; }
                    d / t0.elapsed().as_secs_f32().max(0.01)
                });
                car.last_heading = Some((heading, Instant::now()));
                let yaw = (turn + herr * 4.0).clamp(-4.0, 4.0);
                match n_spin {
                    Some(f) if herr.abs() < 0.6 => {
                        cmd::invoke(f, Args::new().handle(Handle(engine::script_handle(car.ptr))).vec3(Vec3::new(0.0, 0.0, yaw)), 0);
                    }
                    _ => {
                        engine::set_entity_heading(car.ptr, cur + herr * 0.5);
                        snaps += 1;
                    }
                }
            }
        }
        self.car_err_max = err_max;
        self.heading_snaps += snaps;
        car.params_cleanup();
    }

    fn tick(&mut self, peers: &mut [Peer]) {
        // Death announcer (other players): "<name> died", or "You killed <name>" when our hit landed in the
        // last 3 s (shooter decides, A79). Edges only; a player first seen dead isn't announced.
        if death_alerts() {
            let mut lines = Vec::new();
            for p in peers.iter() {
                let was = self.peer_dead.insert(p.id, p.dead);
                if p.dead && was == Some(false) {
                    let ours = self.hit_on.get(&p.id).is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                    lines.push(if ours { format!("You killed {}", p.name) } else { format!("{} died", p.name) });
                }
            }
            self.peer_dead.retain(|id, _| peers.iter().any(|p| p.id == *id));
            self.hit_on.retain(|_, t| t.elapsed() < Duration::from_secs(10));
            if !lines.is_empty() {
                self.deaths_announced += lines.len() as u64;
                self.last_death_msg = lines.join(" / ");
                announce(lines.into_iter());
            }
        }
        let local = engine::local_ped();
        let local_ok =
            engine::Pool::Peds.slot_of(local).is_some() && super::puppet::human_ped(local);
        if local_ok {
            // SAFETY: a live human ped (checked above); both sites validated in install.
            let (h, max) = unsafe { engine::health_and_max(local) };
            let dead = unsafe { engine::death_state(local) } >= g::death_state::DYING || h <= 0.0;
            if !dead && car_guard_on() {
                self.car_guard(local);
            }
            self.weather_sync();
            self.scare_npcs(local);
            crumb("npc-combat");
            if N_BULLET_AT.load(Relaxed) == 0 {
                if let Some(n) = self.native(N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY) {
                    N_BULLET_AT.store(n, Relaxed);
                }
            }
            if N_HIDE_AT.load(Relaxed) == 0 {
                if let Some(n) = self.native(N_HIDE_PED_WEAPONS) {
                    N_HIDE_AT.store(n, Relaxed);
                }
            }
            self.wanted_tick(local);
            self.objects_tick(local);
            self.npc_combat_host(local);
            self.npc_combat_apply(local);
            self.veh_status_tick(local);
            self.veh_preset_tick();
            // A111: is the local player thrown about? On foot, a jump of more than 1.5 m between two ticks or
            // a speed no walker has (over 9 m/s flat, over 6 m/s up) counts as a jolt, with what was nearest.
            if !dead && unsafe { engine::ped_vehicle(local) }.is_none() {
                let here = unsafe { engine::position(local) };
                let v = unsafe { engine::velocity(local) }.unwrap_or(Vec3::new(0.0, 0.0, 0.0));
                let jumped = self.jolt_last.is_some_and(|(p, t)| t.elapsed() < Duration::from_millis(150) && p.distance(here) > 1.5);
                let thrown = v.x.hypot(v.y) > 9.0 || v.z > 6.0;
                if (jumped || thrown) && self.jolt_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(700)) {
                    self.jolt_at = Some(Instant::now());
                    let near = |it: &mut dyn Iterator<Item = usize>| it.map(|p| unsafe { engine::position(p) }.distance(here)).fold(f32::INFINITY, f32::min);
                    let car = near(&mut self.amb_cars.values().map(|(c, _, _)| c.ptr).chain(self.amb_parked.values().map(|(c, _, _)| c.ptr)).chain(self.cars.values().map(|c| c.ptr)));
                    let ped = near(&mut self.amb_peds.values().map(|(a, _, _, _)| a.ptr).chain(self.actors.values().map(|a| a.ptr)));
                    JOLTS.fetch_add(1, Relaxed);
                    if let Ok(mut n) = JOLT_NOTE.lock() {
                        *n = format!("{} speed={:.1} up={:.1} nearest_car_copy={car:.1}m nearest_ped_copy={ped:.1}m", if jumped { "jump" } else { "thrown" }, v.x.hypot(v.y), v.z);
                    }
                    if car < 4.0 { JOLTS_BY_CAR.fetch_add(1, Relaxed); } else if ped < 1.5 { JOLTS_BY_PED.fetch_add(1, Relaxed); }
                }
                // Moved without being thrown: a standing player sliding along at walking pace (c93-42: 8-11 m in
                // 10 s with no jolt counted). Counted per tick with what was nearest.
                if v.x.hypot(v.y) > 0.4 {
                    let near = |it: &mut dyn Iterator<Item = usize>| it.map(|p| unsafe { engine::position(p) }.distance(here)).fold(f32::INFINITY, f32::min);
                    let car = near(&mut self.amb_cars.values().map(|(c, _, _)| c.ptr).chain(self.amb_parked.values().map(|(c, _, _)| c.ptr)).chain(self.cars.values().map(|c| c.ptr)));
                    let ped = near(&mut self.amb_peds.values().map(|(a, _, _, _)| a.ptr).chain(self.actors.values().map(|a| a.ptr)));
                    MOVE_TICKS.fetch_add(1, Relaxed);
                    // Nearest of every ped and vehicle in the game, ours or the title's own, with what it is.
                    let kind_ped = |w: &World, p: usize| if w.amb_peds.values().any(|(a, _, _, _)| a.ptr == p) { "copy" } else if w.actors.values().any(|a| a.ptr == p) { "player-body" } else { "own-npc" };
                    let kind_car = |w: &World, c: usize| if w.amb_cars.values().any(|(k, _, _)| k.ptr == c) { "traffic-copy" } else if w.amb_parked.values().any(|(k, _, _)| k.ptr == c) { "parked-copy" } else if w.cars.values().any(|k| k.ptr == c) { "player-car" } else { "own-car" };
                    let np = engine::Pool::Peds.live().into_iter().filter(|p| *p != local).map(|p| (unsafe { engine::position(p) }.distance(here), p)).min_by(|a, b| a.0.total_cmp(&b.0));
                    let nc = engine::Pool::Vehicles.live().into_iter().map(|c| (unsafe { engine::position(c) }.distance(here), c)).min_by(|a, b| a.0.total_cmp(&b.0));
                    let (pd, pk) = np.map_or((f32::INFINITY, "-"), |(d, p)| (d, kind_ped(self, p)));
                    let (cd, ck, cv) = nc.map_or((f32::INFINITY, "-", 0.0), |(d, c)| (d, kind_car(self, c), unsafe { engine::velocity(c) }.map_or(0.0, |v| v.x.hypot(v.y))));
                    if pd < 1.3 { MOVE_BY_PED.fetch_add(1, Relaxed); } else if cd < 3.5 { MOVE_BY_CAR.fetch_add(1, Relaxed); }
                    if let Ok(mut m) = MOVE_KINDS.lock() {
                        let key = if pd < 1.3 { format!("ped:{pk}") } else if cd < 3.5 { format!("car:{ck}") } else { "nothing-near".to_string() };
                        *m.entry(key).or_insert(0) += 1;
                    }
                    if let Ok(mut n) = MOVE_NOTE.lock() {
                        *n = format!("speed={:.1} nearest_ped={pd:.1}m({pk}) nearest_car={cd:.1}m({ck},{cv:.0}mps) copies_within_1.3m={}", v.x.hypot(v.y), if ped < 1.3 { "yes" } else { "no" });
                    }
                    let _ = car;
                }
                self.jolt_last = Some((here, Instant::now()));
            } else {
                self.jolt_last = None;
            }
            // A70 diagnostics: the three nearest vehicles (model low 32 bits, position), every 5 s.
            if self.near_read.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                self.near_read = Some(Instant::now());
                let me = unsafe { engine::position(local) };
                let mut near: Vec<(f32, usize)> = engine::Pool::Vehicles
                    .live()
                    .into_iter()
                    .map(|c| (unsafe { engine::position(c) }.distance(me), c))
                    .collect();
                near.sort_by(|a, b| a.0.total_cmp(&b.0));
                self.near_cars = near
                    .iter()
                    .take(3)
                    .map(|(d, c)| {
                        let at = unsafe { engine::position(*c) };
                        let h = unsafe { engine::heading(*c) };
                        format!("{:08x}@({:.1},{:.1},{:.1}) h{:.2} {:.0}m", unsafe { engine::model_of(*c) } as u32, at.x, at.y, at.z, h, d)
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
            }
            // A80: when another player hosts ambient sync, our own traffic and pedestrians stop spawning
            // (the host's arrive through ambient_apply). Back to normal when hosting ends.
            let host = AMBIENT_HOST.load(Relaxed);
            let suppress = self.test_suppress || (host & 0xff != 0 && host & 0x100 == 0);
            // A118: the host changed. We followed another player and now host our own area (that player went
            // away, or left): the copies stay, as our own NPCs. We follow a different host than before: its keys
            // are its own, so the old copies go and the new host's arrive.
            if host != self.amb_host_prev {
                let prev = std::mem::replace(&mut self.amb_host_prev, host);
                self.veh_look_sent.clear();
                self.amb_swap.clear();
                let followed = prev & 0xff != 0 && prev & 0x100 == 0;
                if prev & 0x100 != 0 && host & 0xff != 0 && host & 0x100 == 0 && handover_on() {
                    self.claim_until = Some(Instant::now() + Duration::from_millis(CLAIM_MS));
                    HANDBACKS.fetch_add(1, Relaxed);
                }
                if followed && host & 0x100 != 0 {
                    crumb("unshadow");
                    self.unshadow();
                }
                if followed && host & 0x100 != 0 && handover_on() {
                    crumb("adopt-copies");
                    self.adopt_copies();
                } else if followed && host & 0xff != 0 {
                    crumb("drop-copies");
                    self.drop_copies();
                }
            }
            let claiming = self.claim_until.is_some_and(|t| Instant::now() < t);
            self.handed_tick(local, suppress && !claiming);
            let (n_veh_frame, n_ped_frame, n_ped, n_veh) = (
                self.native(N_SET_RANDOM_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME),
                self.native(N_SET_SCENARIO_PED_DENSITY_MULTIPLIER_THIS_FRAME),
                self.native(N_SET_PED_DENSITY_MULTIPLIER),
                self.native(N_SET_VEHICLE_DENSITY_MULTIPLIER),
            );
            if suppress {
                unsafe {
                    for f in [n_veh_frame, n_ped_frame].into_iter().flatten() {
                        cmd::invoke(f, Args::new().f32(0.0), 0);
                    }
                    if !self.suppressed {
                        for f in [n_ped, n_veh].into_iter().flatten() {
                            cmd::invoke(f, Args::new().f32(0.0), 0);
                        }
                    }
                }
                self.suppressed = true;
                self.suppress_ticks += 1;
                // Density multipliers only stop new spawns: clear our own traffic already near us (up to 2
                // cars, with their occupants, every 0.5 s) so the host's cars aren't doubled by ours.
                if !claiming && clear_local_traffic() && TEST_AMB_PARTS_OFF.load(Relaxed) & 4 == 0 && self.clear_last.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                    self.clear_last = Some(Instant::now());
                    crumb("clear-traffic");
                    self.clear_local_traffic(local, 2);
                    crumb("clear-parked");
                    // 3 per half second (was 1): c93-44 found 2-7 of our own standing cars within 90 m that the
                    // host does not have.
                    self.clear_local_parked(local, 3);
                    crumb("after-clear");
                    if ambient_peds_on() {
                        // 8 per half second (was 3): our own walkers must go faster than the title makes
                        // them, or a player sees NPCs the host does not have.
                        self.clear_local_walkers(local, 8);
                    }
                }
            } else if self.suppressed {
                unsafe {
                    for f in [n_ped, n_veh].into_iter().flatten() {
                        cmd::invoke(f, Args::new().f32(1.0), 0);
                    }
                }
                self.suppressed = false;
            }
            self.ambient_cars_tick(suppress);
            if ambient_peds_on() {
                self.ambient_peds_tick(suppress);
                if suppress {
                    self.threat_tick();
                    self.rogue_copy_tick();
                    // 0.0.88 (c93-120: the client drew a gun in the store and the guard's copy shot it dead, the
                    // host's guard did nothing): copies don't decide on their own. Every ambient ped here is a copy
                    // of the host's (or our own staff standing in for one); the host's ped reacts and its copy
                    // follows. `REVIVED_COPY_EVENTS=1` lets copies react again.
                    if !copy_events_on() {
                        if let Some(n) = self.native(N_BLOCK_AMBIENT_EVENTS_THIS_FRAME) {
                            unsafe { cmd::invoke(n, Args::new().bool(true), 0) };
                        }
                    }
                }
            }
            if self.test_ambient_echo && self.ambient_echo_last.is_none_or(|t| t.elapsed() >= Duration::from_millis(200)) {
                self.ambient_echo_last = Some(Instant::now());
                let mut echo = self.ambient_scan(48);
                for e in echo.iter_mut() {
                    // 6 m to the car's right, so copy and original don't collide.
                    let (sz, cw) = (e.rot[2], e.rot[3]);
                    let h = 2.0 * sz.atan2(cw);
                    e.pos[0] += (h.cos() * 6.0) as f64;
                    e.pos[1] += (h.sin() * 6.0) as f64;
                }
                ambient_apply(&echo);
                // The echo is its own host: its captured outfits arrive as if relayed (B111's path).
                if let (Ok(mut out), Ok(mut inn)) = (super::AMBIENT_OUTFITS_OUT.lock(), super::AMBIENT_OUTFITS_IN.lock()) {
                    for (k, items) in out.drain(..) {
                        inn.insert(k, items);
                    }
                }
            }
            if self.test_ambient_scan && self.ambient_scan_last.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                self.ambient_scan_last = Some(Instant::now());
                let n = self.ambient_scan(48).len();
                self.ambient_reports += 1;
                self.ambient_reported += n as u64;
            }
            if self.paint.on() {
                self.paint.tick(local);
                if self.menu.log.is_none() && !self.paint.log.is_empty() {
                    self.menu.log = Some(self.paint.log.remove(0));
                }
            }
            let pct = if max > 0.0 { (h / max * 100.0).clamp(0.0, 100.0).round() as u16 } else { 0 };
            super::LOCAL_MODEL.store(unsafe { engine::model_of(local) }, Relaxed);
            // A78: what we hold (HUD's hash) and whether we aim.
            // A98: the item's own hash where we can tell it (the HUD value is slot0 ^ slot1 and no body can be
            // given that), so the other side shows the right gun and our ammo is found for shot detection.
            let held = unsafe { held_item(local) };
            let aiming = unsafe { cmd::call(&g::IS_AIM_CAM_ACTIVE, &Args::new(), 1).bool() };
            // A105: where the camera looks is where we aim and shoot.
            let cam_aim = super::real::live_camera_aim();
            match cam_aim {
                Some((_, f)) if aiming => {
                    let yaw = (-f[0]).atan2(f[1]);
                    let pitch = f[2].clamp(-1.0, 1.0).asin();
                    super::LOCAL_AIM.store(1u64 << 63 | (yaw.to_bits() as u64) << 16 | super::pitch_byte(pitch) as u64, Relaxed);
                }
                _ => super::LOCAL_AIM.store(0, Relaxed),
            }
            // A102: jumping, climbing/vaulting, crouched (bits 33..35; real.rs turns them into state flags).
            let me_h = Handle(unsafe { engine::script_handle(local) });
            let ask = |w: &mut World, hash: u64| w.native(hash).is_some_and(|n| unsafe { cmd::invoke(n, Args::new().handle(me_h), 1).bool() });
            let jumping = ask(self, N_IS_PED_JUMPING);
            let climbing = ask(self, N_IS_PED_CLIMBING) || ask(self, N_IS_PED_VAULTING);
            let ducking = ask(self, N_IS_PED_DUCKING);
            if ask(self, N_IS_PED_SHOOTING) {
                SELF_SHOOTING_TICKS.fetch_add(1, Relaxed);
            }
            super::LOCAL_WEAPON.store(
                1u64 << 63 | (ducking as u64) << 35 | (climbing as u64) << 34 | (jumping as u64) << 33 | (aiming as u64) << 32 | held as u64,
                Relaxed,
            );
            // A78/B103: a drop in the held weapon's ammo is a shot we fired.
            // The command takes the item's 16-byte inventory key by pointer, not the weapon hash
            // (passing the hash crashed the game the moment a gun was drawn, 0.0.41-0.0.43).
            let key = (held != 0 && held != 0x5595_784F).then(|| unsafe {
                let inv = engine::inventory(local);
                let item = if inv == 0 { 0 } else { engine::find_item(inv, held) };
                (item != 0).then(|| {
                    let k0 = engine::rd::<u64>(item + viper_rt::layout::game::inventory::ITEM_KEY);
                    let k1 = engine::rd::<u64>(item + viper_rt::layout::game::inventory::ITEM_KEY + 8);
                    [(k0 >> 32) as u32, k0 as u32, (k1 >> 32) as u32, k1 as u32]
                })
            }).flatten();
            if let Some(key) = key {
                let ammo = unsafe {
                    cmd::call(&g::GET_AMMO_IN_PED_WEAPON, Args::new().handle(Handle(engine::script_handle(local))).ptr(key.as_ptr()), 1).i32()
                };
                if let Some((w, before)) = self.last_ammo {
                    if w == held && ammo < before && before - ammo <= 8 {
                        let at = unsafe { engine::position(local) };
                        let h = unsafe { engine::heading(local) };
                        let shot = ([at.x as f64, at.y as f64, at.z as f64 + 0.6], shot_dir(at, h, cam_aim), held);
                        if let Ok(mut q) = super::LOCAL_SHOTS.lock() {
                            for _ in 0..(before - ammo).min(4) {
                                q.push(shot);
                            }
                        }
                        self.shots_sent += (before - ammo) as u64;
                        self.last_local_shot = Some(Instant::now());
                    }
                }
                self.last_ammo = Some((held, ammo));
            } else {
                self.last_ammo = None;
            }
            if self.outfit_read.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                self.outfit_read = Some(Instant::now());
                if let Some(items) = unsafe { read_outfit(local) } {
                    if let Ok(mut o) = super::LOCAL_OUTFIT.lock() {
                        if *o != items {
                            // Logged when it changes (A77 tests replay it with revived-bot --outfit).
                            let list: Vec<String> = items.iter().map(|[h, v]| format!("{h:08x}:{v}")).collect();
                            self.menu.log = Some(format!("local outfit ({} items): {}", items.len(), list.join(",")));
                        }
                        *o = items;
                    }
                }
            }
            super::LOCAL_LIFE.store(super::LIFE_VALID | pct | if dead { super::LIFE_DEAD } else { 0 }, Relaxed);
            // Death announcer (local): who killed us, if a player's hit landed in the last 8 s (a90-01: with a
            // 3 s window, 3 of 5 deaths from a bot's hits came out as "You died").
            if dead && !self.local_was_dead && death_alerts() {
                let killer = self
                    .hit_by
                    .filter(|(_, t)| t.elapsed() < Duration::from_secs(8))
                    .and_then(|(id, _)| peers.iter().find(|p| p.id == id).map(|p| p.name.clone()));
                self.hit_by = None;
                let msg = match killer {
                    Some(name) => format!("{name} killed you"),
                    None => "You died".to_string(),
                };
                self.last_death_msg.clone_from(&msg);
                announce(std::iter::once(msg));
                self.deaths_announced += 1;
            }
            self.local_was_dead = dead;
            // A79: hits other players' shots did to us (shooter decides): our own health drops the
            // game's way, so death, ragdoll and the death cam follow and DEAD goes out as usual.
            if let Some((dmg, every)) = self.test_hit_self {
                if self.test_hit_last.is_none_or(|t| t.elapsed().as_secs_f32() >= every)
                    && INTERACTIVE.load(Relaxed)
                    && !self.actors.is_empty()
                {
                    self.test_hit_last = Some(Instant::now());
                    if let Ok(mut q) = super::REMOTE_HITS.lock() {
                        q.push((0, dmg));
                    }
                }
            }
            let hits: Vec<(u8, u16)> = super::REMOTE_HITS.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
            if let Some((by, _)) = hits.iter().rev().find(|(by, _)| *by != 0) {
                self.hit_by = Some((*by, Instant::now()));
            }
            if !hits.is_empty() && !dead {
                let total: u32 = hits.iter().map(|(_, d)| *d as u32).sum();
                self.hits_taken += hits.len() as u64;
                self.damage_taken += total as u64;
                unsafe { set_health(local, (h - total as f32).max(0.0)) };
            }
            if !dead {
                self.dead_since = None;
            }
            // Test hook (runner only): kill the local player N s after it first stands in the world.
            // Counted over continuous interactive world time (cutscenes and loads reset it).
            if !INTERACTIVE.load(Relaxed) {
                self.world_since = None;
            }
            let since = INTERACTIVE.load(Relaxed).then(|| *self.world_since.get_or_insert_with(Instant::now));
            self.probe_wanted(local, since);
            self.probe_ambient_road(local, INTERACTIVE.load(Relaxed));
            let watch_peers: Vec<(u8, String, Vec3)> = peers.iter().map(|p| (p.id, p.name.clone(), p.at)).collect();
            self.probe_grey(local, since, &watch_peers);
            if self.menu.log.is_none() && !self.grey.log.is_empty() {
                self.menu.log = Some(self.grey.log.remove(0));
            }
            if amb_mission() && N_RELEASE.load(Relaxed) == 0 {
                if let Some(n) = self.native(N_SET_ENTITY_AS_MISSION_ENTITY) {
                    N_RELEASE.store(n as u64, Relaxed);
                }
            }
            bury_cars();
            crumb("clock");
            self.clock_sync();
            crumb("commands");
            if let Some(v) = unsafe { engine::ped_vehicle(local) } {
                if !self.local_cars.contains(&v) {
                    if self.local_cars.len() >= 16 {
                        self.local_cars.remove(0);
                    }
                    self.local_cars.push(v);
                }
            }
            self.run_commands(local, peers);
            crumb("after-commands");
            self.cmd.flush();
            if let Some(at) = self
                .self_kill_at
                .take_if(|at| !dead && since.is_some_and(|t| t.elapsed().as_secs_f32() >= *at))
            {
                unsafe { set_health(local, 0.0) };
                self.detail = format!("test: local player killed at {at:.0} s");
            }
            if let Some((low, at, h, when)) = self.test_car {
                if since.is_some_and(|t| t.elapsed().as_secs_f32() >= when) && !self.actors.is_empty() {
                    if let Some(model_id) = self.models.vehicle(low, 254, at) {
                        self.test_car = None;
                        self.models.done(254);
                        if let Some((ptr, params)) = veh_room().then(|| engine::create_vehicle(model_id, at, h)).flatten() {
                            let awake = unsafe { engine::add_entity_to_world_and_wake(ptr) };
                            self.test_cars.push(Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: None, finished: false, ptr, model: low, params, born: Instant::now(), awake, seated: false, adopted: false, started: false, last_heading: None });
                            self.detail = format!("test: spawned car {low:08x} at ({:.1},{:.1})", at.x, at.y);
                        }
                    }
                }
            }
            // 0.0.86 (tester 2026-12-09: "turn the slow mo off during focus"): with other players around, no
            // slow motion at all here (focus aiming included): the game's time scale goes back to 1 whenever it
            // is below. `REVIVED_SLOWMO=1` lets it be (single player feel).
            if !dead && !peers.is_empty() && slowmo_blocked_on() {
                if let Some(v) = time_scale_now().filter(|v| *v < 0.99) {
                    SLOWMO_MIN.fetch_min((v.max(0.0) * 1000.0) as u64, Relaxed);
                    if engine::set_time_scale(1.0) {
                        SLOWMO_RESET.fetch_add(1, Relaxed);
                    }
                }
            }
            // The death slow-motion is local only: keep this game at normal speed while dead, so
            // other players' bodies keep real time here and what we send isn't time-warped.
            if dead {
                if let Some(v) = time_scale_now() {
                    self.dead_scale_min = self.dead_scale_min.min(v);
                }
                let d = self.dead_since.get_or_insert_with(Instant::now);
                self.dead_secs = d.elapsed().as_secs_f32();
                self.dead_ticks += 1;
                if engine::set_time_scale(1.0) {
                    self.time_kept += 1;
                } else {
                    self.time_blocked += 1;
                }
            }
        }
        self.retiring.retain(|(ptr, generation)| {
            let live = engine::Pool::Peds.slot_of(*ptr) == Some(*generation);
            if !live {
                self.retired += 1;
            }
            live
        });
        let respawned = &mut self.respawns;
        self.actors.retain(|id, a| {
            let peer = peers.iter().find(|p| p.id == *id);
            // A killed body whose player is alive again: replaced at the respawn point.
            let back = a.killed.is_some() && peer.is_some_and(|p| !p.dead);
            if back {
                *respawned += 1;
            }
            if peer.is_some() && a.live() && !back {
                return true;
            }
            a.release_outfit();
            if a.live() {
                unsafe { engine::delete_ped(a.ptr) };
                self.retiring.push((a.ptr, a.generation));
                self.removed += 1;
            }
            false
        });
        // A78/B103: other players' shots, fired by their bodies (the game's muzzle flash and sound).
        let n_bullet = if bullet_shots() { self.native(N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY) } else { None };
        crumb("shots");
        let natives: BTreeMap<u64, usize> = if body_fire() {
            [N_SET_PED_INFINITE_AMMO_CLIP, N_REFILL_AMMO_IN_CURRENT_PED_WEAPON, N_IS_PED_SHOOTING]
                .into_iter()
                .filter_map(|h| self.native(h).map(|n| (h, n)))
                .collect()
        } else {
            BTreeMap::new()
        };
        // Is any body firing its own gun this tick? (the proof for A108)
        if let Some(n) = natives.get(&N_IS_PED_SHOOTING).copied() {
            for a in self.actors.values().filter(|a| a.live() && a.dressed) {
                if unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(a.ptr))), 1).bool() } {
                    BODY_SHOOTING_TICKS.fetch_add(1, Relaxed);
                }
            }
        }
        let shots: Vec<(u8, [f64; 3], [f32; 3], u32)> = super::REMOTE_SHOTS.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
        for (id, origin, dir, weapon) in shots {
            let Some(actor) = self.actors.get_mut(&id).filter(|a| a.live() && a.dressed) else { continue };
            if weapon != 0 && actor.weapon_shown == 0 {
                unsafe { arm(actor, weapon) };
                continue; // the gun has to be in hand first
            }
            let target = Vec3::new(
                (origin[0] + dir[0] as f64 * 60.0) as f32,
                (origin[1] + dir[1] as f64 * 60.0) as f32,
                (origin[2] + dir[2] as f64 * 60.0) as f32,
            );
            if let Ok(mut l) = LAST_SHOT_SEEN.lock() {
                *l = format!("dir={:.2},{:.2},{:.2} target={:.1},{:.1},{:.1}", dir[0], dir[1], dir[2], target.x, target.y, target.z);
            }
            let body = Handle(unsafe { engine::script_handle(actor.ptr) });
            // A108 (opt-in, REVIVED_BODY_FIRE=1): the title ignored SET_PED_SHOOTS_AT_COORD for our bodies
            // (a78-01). Try with a full, endless clip, so the body's own gun fires and plays its animation.
            if body_fire() {
                for hash in [N_SET_PED_INFINITE_AMMO_CLIP, N_REFILL_AMMO_IN_CURRENT_PED_WEAPON] {
                    if let Some(n) = natives.get(&hash).copied() {
                        unsafe {
                            if hash == N_SET_PED_INFINITE_AMMO_CLIP {
                                cmd::invoke(n, Args::new().handle(body).bool(true), 0);
                            } else {
                                cmd::invoke(n, Args::new().handle(body), 1);
                            }
                        }
                    }
                }
            }
            unsafe {
                cmd::call(&g::SET_PED_SHOOTS_AT_COORD, Args::new().handle(body).vec3(target).bool(true), 0);
            }
            // A78: the game ignores SET_PED_SHOOTS_AT_COORD for our bodies (a78-01: ammo never drops), so fire
            // a real bullet from just in front of the body along their aim: tracer, sound and impacts play here.
            // Damage 0: hits are the shooter's call (A79), not this bullet's.
            if bullet_shots() {
                if let Some(f) = n_bullet {
                    let at = unsafe { engine::position(actor.ptr) };
                    let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt().max(1e-3);
                    let (fx, fy) = (dir[0] / len, dir[1] / len);
                    // Turn the body to the shot and start the bullet at its gun hand: 0.5 m ahead, 0.2 m to
                    // the right, chest height (the root is at the hips), aimed where the shooter aimed.
                    let h = (-fx).atan2(fy);
                    unsafe { engine::set_ped_heading(actor.ptr, h) };
                    actor.aim = Some((h, Instant::now() + Duration::from_millis(1500)));
                    let from = Vec3::new(at.x + fx * 0.5 + fy * 0.2, at.y + fy * 0.5 - fx * 0.2, at.z + 0.45);
                    // Runner proof (REVIVED_TEST_BULLET_AT_ME=damage): aim at the local player with damage,
                    // so our health dropping shows the bullet is real.
                    let (from, target, damage) = match test_bullet_at_me() {
                        Some(d) => {
                            // Straight down from 2.5 m above us: nothing in the way.
                            let me = unsafe { engine::position(engine::local_ped()) };
                            (Vec3::new(me.x + 0.2, me.y, me.z + 2.5), Vec3::new(me.x, me.y, me.z), d)
                        }
                        None => (from, target, 0),
                    };
                    // a78-06: the game drops the bullet when the owner/ignore entity is one of our bodies (a78-03..05:
                    // no effect), and fires it with no owner (bit 1). Bits for runner tests (REVIVED_BULLET_VARIANT,
                    // default 1): 1 = no owner/ignore, 2 = 4th arg false, 4 = speed 1000 instead of -1.
                    let v = bullet_variant();
                    unsafe {
                        cmd::invoke(
                            f,
                            Args::new()
                                .vec3(from)
                                .vec3(target)
                                .i32(damage)
                                .bool(v & 2 == 0)
                                .u32(actor.weapon_shown)
                                .handle(if v & 1 != 0 { Handle::NONE } else { body })
                                .bool(true)
                                .f32(if v & 4 != 0 { 1000.0 } else { -1.0 })
                                .bool(false)
                                .handle(if v & 1 != 0 { Handle::NONE } else { body })
                                .handle(Handle::NONE),
                            0,
                        );
                    }
                    self.shots_bullet += 1;
                }
            }
            self.shots_played += 1;
            // A116: a remote player's shot; on the world host the NPCs near it are made to run (below).
            self.scares.push((actor.ptr, unsafe { engine::position(actor.ptr) }));
            // Proof the game fired: the body's own ammo drops (checked against the last read).
            if let Some(n) = unsafe { ammo_of(actor.ptr, actor.weapon_shown) } {
                if let Some(before) = actor.ammo_seen {
                    if n < before {
                        self.shots_fired_real += 1;
                    }
                }
                actor.ammo_seen = Some(n);
                self.gunner_ammo = n;
            }
        }
        self.retry.retain(|id, _| peers.iter().any(|p| p.id == *id));
        self.parked.retain(|c| c.live());
        self.parked.iter_mut().for_each(Car::params_cleanup);
        self.test_cars.retain(|c| c.live());
        self.test_cars.iter_mut().for_each(Car::params_cleanup);
        let gone: Vec<u8> = self.cars.keys().copied().filter(|id| !peers.iter().any(|p| p.id == *id)).collect();
        for id in gone {
            if let Some(car) = self.cars.remove(&id) {
                car.remove();
            }
        }
        let n_stand_still = self.native(N_TASK_STAND_STILL);
        let (n_jump, n_climb, n_duck) = (self.native(N_TASK_JUMP), self.native(N_TASK_CLIMB), self.native(N_TASK_DUCK));
        for p in peers.iter_mut() {
            p.tag = None;
            if !local_ok {
                continue;
            }
            if !self.actors.contains_key(&p.id)
                && self
                    .retry
                    .get(&p.id)
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                self.retry.insert(p.id, Instant::now());
                let local_hash = unsafe { engine::model_of(local) };
                // A77: the remote player's own model once it's streamed in; until then (or if it
                // never resolves, after 10 s) the local player's model, which is always resident.
                let want = self.models.resolve(p.model).filter(|h| *h != local_hash);
                let remote = want.and_then(|h| self.models.ready(h, p.id));
                let waited = self.models.waited(p.id);
                if want.is_some() && remote.is_none() && waited < Duration::from_secs(10) {
                    self.detail = format!("streaming model for #{}", p.id);
                    continue;
                }
                let own_model = remote.is_none();
                let have_outfit = super::REMOTE_OUTFITS.lock().is_ok_and(|m| m.get(&p.id).is_some_and(|o| !o.is_empty()));
                if !own_model && !have_outfit && waited < Duration::from_secs(15) {
                    // A different character with no outfit yet would be invisible: wait for it.
                    self.models.wait(p.id);
                    self.detail = format!("waiting for #{}'s outfit", p.id);
                    continue;
                }
                let (own_model, remote) = if !own_model && !have_outfit { (true, None) } else { (own_model, remote) };
                let hash = remote.unwrap_or(local_hash);
                let _ = own_model;
                if let Some(model) =
                    engine::lookup_model(hash).filter(|m| m.kind == g::archetype::TYPE_PED)
                {
                    // The current player's own live model is already resident.
                    let ptr = engine::create_ped(model.id, p.at, p.heading);
                    if let Some(generation) =
                        engine::Pool::Peds.slot_of(ptr).filter(|_| ptr != local)
                    {
                        let mut actor = Actor {
                            ptr,
                            generation,
                            outfit: None,
                        outfit_applied: None,
                            origin: p.at,
                            last_goal: None,
                            off_since: None,
                            high_since: None,
                            high_fixed: None,
                            pinned: false,
                            was_jump: false,
                            was_climb: false,
                            arm_check: None,
                            arm_retries: 0,
                            aim_at: None,
                            held: None,
                            dressed: false,
                            killed: None,
                            own_outfit: false,
                            weapon_shown: 0,
                            arming: None,
                            ammo_seen: None,
                            health_seen: None,
                            aim: None,
                        };
                        if !own_model {
                            self.remote_models += 1;
                        }
                        // Their own outfit when it has arrived; else (same model only) ours for now.
                        let theirs = super::REMOTE_OUTFITS.lock().ok().and_then(|m| m.get(&p.id).cloned());
                        match theirs {
                            Some(items) if !items.is_empty() => {
                                actor.stream_items(&items);
                                actor.own_outfit = true;
                                self.own_outfits += 1;
                                self.body_worn.insert(p.id, outfit_fold(&items));
                                self.body_extra.remove(&p.id);
                            }
                            _ => actor.stream(local),
                        }
                        self.models.done(p.id);
                        self.actors.insert(p.id, actor);
                        self.created += 1;
                    } else {
                        self.detail = "game refused spawn".into()
                    }
                } else {
                    self.detail = "local model unavailable".into()
                }
            }
            let n_can_ragdoll = self.native(trainer::N_SET_PED_CAN_RAGDOLL);
            if let Some(actor) = self.actors.get_mut(&p.id) {
                if !actor.own_outfit && actor.outfit.is_none() && actor.live() {
                    if let Some(items) = super::REMOTE_OUTFITS.lock().ok().and_then(|m| m.get(&p.id).cloned()).filter(|i| !i.is_empty()) {
                        actor.stream_items(&items);
                        actor.own_outfit = true;
                        self.own_outfits += 1;
                        self.body_worn.insert(p.id, outfit_fold(&items));
                        self.body_extra.remove(&p.id);
                    }
                }
                // A123 (c93-70/71/74: a mask, body armor or bag reached the other player only when the body
                // was made anew, 11 to 143 s later): the player's list changed, so the same body is dressed
                // again from it. Not while an outfit of ours is still streaming or held.
                if actor.own_outfit && actor.outfit.is_none() && actor.dressed && actor.live() {
                    if let Some(items) = body_list(p.id) {
                        let fold = outfit_fold(&items);
                        if self.body_worn.get(&p.id) != Some(&fold) {
                            actor.stream_items(&items);
                            self.body_worn.insert(p.id, fold);
                            self.body_extra.remove(&p.id);
                            BODIES_REDRESSED.fetch_add(1, Relaxed);
                        } else if body_refs_on() {
                            // The player's outfit assets: a player on foot has none of its own; the stash bag
                            // is one (c93-71/74: `38c6b1c7.44e21c90.ff0f0401` while the bag is carried). The
                            // title's way, as for NPC copies: stream the asset, apply it when it is loaded.
                            let (_, _, refs) = outfit_unpack(&items);
                            if let Some(r) = refs.last().copied() {
                                let (lo, hi) = (r[0] as u64 | (r[1] as u64) << 32, r[2] as u64);
                                match self.body_extra.get(&p.id).copied().filter(|(q, _, _)| *q == r) {
                                    None => {
                                        // SAFETY: the title's own call (as its script outfit request makes it).
                                        let ok = unsafe { preset_stream(r) };
                                        body_ref_note(format!("#{} stream={ok} mode={}", p.id, body_ref_mode()));
                                        self.body_extra.insert(p.id, (r, Instant::now(), if ok { 0 } else { 2 }));
                                    }
                                    Some((_, since, 0)) => unsafe {
                                        if cmd::call(&g::OUTFIT_REQUEST_IS_LOADED, Args::new().u64(lo).u64(hi), 1).bool() {
                                            let ok = if body_ref_mode() == 3 {
                                                // The asset is in memory: dress the body again, this time with
                                                // the reference in its outfit.
                                                if let Ok(mut l) = BODY_REFS_LOADED.lock() {
                                                    if !l.contains(&r) {
                                                        l.push(r);
                                                    }
                                                }
                                                actor.stream_items(&items);
                                                true
                                            } else {
                                                cmd::call(&g::PED_APPLY_OUTFIT_REQUEST, Args::new().handle(Handle(engine::script_handle(actor.ptr))).u64(lo).u64(hi).bool(body_ref_mode() == 2), 1).bool()
                                            };
                                            body_ref_note(format!("#{} loaded_after={:.1}s mode={} done={ok} refs_set={}", p.id, since.elapsed().as_secs_f32(), body_ref_mode(), OUTFIT_REFS_SET.load(Relaxed)));
                                            self.body_extra.insert(p.id, (r, since, if ok { 1 } else { 2 }));
                                            BODY_EXTRAS_APPLIED.fetch_add(ok as u64, Relaxed);
                                        } else if since.elapsed() > Duration::from_secs(25) {
                                            body_ref_note(format!("#{} not_loaded_in_25s", p.id));
                                            self.body_extra.insert(p.id, (r, since, 2));
                                        }
                                    },
                                    Some(_) => {}
                                }
                            }
                        }
                    }
                }
                // Dressing runs in and out of vehicles.
                actor.dress();
                if actor.live() && actor.dressed && p.vehicle.is_none() {
                    crumb("body-arm");
                    match unsafe { arm(actor, p.weapon) } {
                        Arm::Drawn => {
                            self.weapons_drawn += 1;
                            actor.arm_check = Some(Instant::now());
                            actor.arm_retries = 0;
                        }
                        Arm::Unknown => self.weapons_unknown += 1,
                        Arm::Waiting => {}
                        // A98 (c93-14: the body still held the rifle 6 s after its player took the shotgun):
                        // check what the body really holds every 1.5 s and ask again, up to 6 times.
                        Arm::Same => {
                            let want = actor.weapon_shown;
                            // A123 (c93-74 m3: the body still showed the pistol 41 s after its player had put
                            // it away): the same check for "nothing in hand", which was never looked at.
                            if want == 0 && actor.arm_check.is_none_or(|t| t.elapsed() >= Duration::from_millis(1500)) {
                                actor.arm_check = Some(Instant::now());
                                let have = unsafe { held_item(actor.ptr) };
                                if have == 0 || have == UNARMED || !engine::weapon_exists(have) {
                                    actor.arm_retries = 0;
                                } else if actor.arm_retries < 6 {
                                    actor.arm_retries += 1;
                                    UNARM_RETRIES.fetch_add(1, Relaxed);
                                    unsafe {
                                        cmd::call(&g::SET_CURRENT_PED_WEAPON, Args::new().handle(Handle(engine::script_handle(actor.ptr))).u32(UNARMED).bool(true), 0);
                                        put_away(actor.ptr);
                                    }
                                }
                            }
                            if want != 0 && engine::weapon_exists(want) && actor.arm_check.is_none_or(|t| t.elapsed() >= Duration::from_millis(1500)) {
                                actor.arm_check = Some(Instant::now());
                                let have = unsafe { held_item(actor.ptr) };
                                if have == want {
                                    actor.arm_retries = 0;
                                } else if actor.arm_retries < 6 {
                                    actor.arm_retries += 1;
                                    cmd_file::ARM_RETRIES.fetch_add(1, Relaxed);
                                    unsafe {
                                        let body = Handle(engine::script_handle(actor.ptr));
                                        cmd::call(&g::SET_CURRENT_PED_WEAPON, Args::new().handle(body).u32(want).bool(true), 0);
                                        let inv = engine::inventory(actor.ptr);
                                        let item = if inv == 0 { 0 } else { engine::find_item(inv, want) };
                                        if item != 0 {
                                            engine::draw_item(actor.ptr, item);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // Test hook: hurt this body as if our shot did (marks our last shot as now).
                if let Some((dmg, every)) = self.test_damage_body {
                    if actor.live() && actor.dressed && actor.killed.is_none() && actor.health_seen.is_some()
                        && self.test_damage_last.is_none_or(|t| t.elapsed().as_secs_f32() >= every)
                    {
                        self.test_damage_last = Some(Instant::now());
                        self.last_local_shot = Some(Instant::now());
                        let (h, _) = unsafe { engine::health_and_max(actor.ptr) };
                        unsafe { set_health(actor.ptr, (h - dmg).max(1.0)) };
                    }
                }
                // A79 (shooter decides): damage this body took here is reported to its player when we
                // fired in the last 1.5 s, then undone, so a body only dies when its player does.
                if !p.dead && actor.killed.is_none() && actor.live() && actor.dressed {
                    let (h, _) = unsafe { engine::health_and_max(actor.ptr) };
                    match actor.health_seen {
                        Some(before) if h < before - 0.5 => {
                            if self.last_local_shot.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                                let dmg = (before - h).round().clamp(1.0, u16::MAX as f32) as u16;
                                if let Ok(mut q) = super::LOCAL_HITS.lock() {
                                    if q.len() < 64 {
                                        q.push((p.id, dmg));
                                    }
                                }
                                self.hit_on.insert(p.id, Instant::now());
                                self.hits_sent += 1;
                            } else {
                                self.hits_ignored += 1;
                            }
                            unsafe { set_health(actor.ptr, before) };
                        }
                        _ if h > 0.0 => actor.health_seen = Some(h),
                        _ => {}
                    }
                }
                if p.dead && actor.killed.is_none() && actor.live() {
                    // The game's own death: health to 0 (ragdoll and death animation included). Bodies have ragdoll off
                    // (0.0.84, trainer.rs): on again for the fall.
                    if let Some(n) = n_can_ragdoll {
                        unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(actor.ptr))).bool(true), 0) };
                    }
                    unsafe { set_health(actor.ptr, 0.0) };
                    actor.killed = Some(Instant::now());
                    self.deaths += 1;
                }
                if let Some(t) = actor.killed {
                    if self.last_death_state.is_none() && t.elapsed() >= Duration::from_secs(1) && actor.live() {
                        self.last_death_state = Some(unsafe { engine::death_state(actor.ptr) });
                    }
                    // A dead body isn't driven; its tag stays (dimmed) where it lies.
                    let pos = unsafe { engine::position(actor.ptr) };
                    let cam = super::real::live_camera().or(p.camera);
                    let head = [pos.x as f64, pos.y as f64, pos.z as f64 + 0.3];
                    p.dist = cam.map_or(f32::NAN, |c| c.distance(head) as f32);
                    p.tag = cam.and_then(|c| c.project(head));
                    continue;
                }
                if let Some(v) = p.vehicle {
                    // A70: in a vehicle: the car follows their transform, the body sits in it.
                    let body = actor.ptr;
                    self.drive_car(p.id, &v, body, p.velocity);
                    let cam = super::real::live_camera().or(p.camera);
                    let head = [v.pos[0], v.pos[1], v.pos[2] + 1.4];
                    p.dist = cam.map_or(f32::NAN, |c| c.distance(head) as f32);
                    p.tag = cam.and_then(|c| c.project(head));
                    p.behind_x = None;
                    continue;
                } else if let Some(car) = { self.entry_wait.remove(&p.id); self.cars.remove(&p.id) } {
                    // Out of the vehicle: the game's own exit (animation), and the car stays parked where
                    // they left it, as it does on their PC. Still inside after 2.5 s: warped out.
                    self.exits += 1;
                    if car.live() {
                        unsafe { leave_vehicle(actor.ptr, car.ptr, false) };
                    }
                    self.leaving.insert(p.id, (car.ptr, Instant::now()));
                    self.parked_of.insert(p.id, car.ptr);
                    self.parked.push(car);
                }
                if let Some((veh, since)) = self.leaving.get(&p.id).copied() {
                    let inside = unsafe { engine::ped_vehicle(actor.ptr) } == Some(veh);
                    if !inside {
                        self.leaving.remove(&p.id);
                        self.exits_clean += 1;
                    } else if since.elapsed() >= Duration::from_millis(2500) {
                        unsafe { leave_vehicle(actor.ptr, veh, true) };
                        if since.elapsed() >= Duration::from_secs(4) {
                            self.leaving.remove(&p.id);
                        }
                    } else {
                        continue; // let the exit animation play before walking them on
                    }
                }
                self.furthest = self
                    .furthest
                    .max(unsafe { engine::position(actor.ptr) }.distance(actor.origin));
                actor.dress();
                let pos = unsafe { engine::position(actor.ptr) };
                // The camera of this very frame (not the net loop's copy), so tags stay glued to
                // heads while the camera turns.
                let cam = super::real::live_camera().or(p.camera);
                let head = [pos.x as f64, pos.y as f64, pos.z as f64 + TAG_ABOVE_ROOT];
                p.dist = cam.map_or(f32::NAN, |c| c.distance(head) as f32);
                p.tag = cam.and_then(|c| c.project(head));
                p.behind_x = match (cam, p.tag) {
                    (Some(c), None) => c
                        .project([2.0 * c.pos[0] - head[0], 2.0 * c.pos[1] - head[1], head[2]])
                        .map(|m| (1.0 - m[0]).clamp(0.0, 1.0)),
                    _ => None,
                };
                let mut goal = p.at;
                if p.velocity.iter().all(|v| v.is_finite()) {
                    goal.x += (p.velocity[0] * 0.45).clamp(-2.0, 2.0);
                    goal.y += (p.velocity[1] * 0.45).clamp(-2.0, 2.0);
                }
                // A99: keep the body on its player. Until now nothing corrected an on-foot body: a stuck nav
                // task left it metres away for as long as it stayed stuck (two-game c93-10: 10-14 m for 20 s),
                // and a body within reach of its goal had no task at all, so the game's own ped AI walked it
                // about while its player stood still (tester: "pause and unpause resyncs"; that rebuilds bodies).
                let speed = if p.velocity.iter().all(|v| v.is_finite()) { p.velocity[0].hypot(p.velocity[1]) } else { 0.0 };
                let err = (pos.x - p.at.x).hypot(pos.y - p.at.y);
                let dz = (pos.z - p.at.z).abs();
                let mut pos = pos;
                if foot_sync() && !p.dead && p.vehicle.is_none() {
                    crumb("body-foot");
                    // A102: jumps and climbs play on the body when the player's flag rises; a body that ends
                    // up at another height than its player (they stand on a car, a wall, a roof) is put there.
                    let handle = Handle(unsafe { engine::script_handle(actor.ptr) });
                    if p.jumping && !actor.was_jump {
                        if let Some(n) = n_jump {
                            unsafe { cmd::invoke(n, Args::new().handle(handle).bool(false), 0) };
                            cmd_file::JUMPS.fetch_add(1, Relaxed);
                        }
                        actor.held = None;
                        actor.last_goal = None;
                    }
                    if p.climbing && !actor.was_climb {
                        if let Some(n) = n_climb {
                            unsafe { cmd::invoke(n, Args::new().handle(handle).bool(false), 0) };
                            cmd_file::CLIMBS.fetch_add(1, Relaxed);
                        }
                        actor.held = None;
                        actor.last_goal = None;
                    }
                    actor.was_jump = p.jumping;
                    actor.was_climb = p.climbing;
                    let airborne = p.jumping || p.climbing || p.velocity[2].abs() > 1.5;
                    if airborne || speed > 0.5 {
                        actor.pinned = false;
                    }
                    if !airborne && dz > 0.45 && err < 3.0 {
                        actor.high_since.get_or_insert_with(Instant::now);
                    } else {
                        actor.high_since = None;
                    }
                    let fix = actor.high_since.is_some_and(|s| s.elapsed() >= Duration::from_millis(400));
                    if fix || (actor.pinned && (dz > 0.15 || err > 0.3)) {
                        if fix {
                            // Twice within 2 s: nothing holds the body up here (the thing they stand on isn't
                            // in this game, or not at that spot), so keep it at their spot while they stand.
                            actor.pinned = actor.high_fixed.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) && speed <= 0.5;
                            actor.high_fixed = Some(Instant::now());
                            cmd_file::HEIGHT_FIXES.fetch_add(1, Relaxed);
                        }
                        unsafe {
                            engine::set_ped_position(actor.ptr, p.at, true);
                            engine::set_ped_heading(actor.ptr, p.heading);
                        }
                        pos = p.at;
                        actor.last_goal = None;
                        actor.high_since = None;
                        actor.off_since = None;
                        actor.held = None;
                    }
                    let dz = (pos.z - p.at.z).abs();
                    // How far behind a walking body may be grows with its player's speed (c93-11: 1.3-2.3 m
                    // behind at 1.5-1.9 m/s is normal following; 2 m off at 0.5 m/s never closed).
                    let allowed = 1.2 + speed;
                    if err > allowed || dz > 3.0 {
                        actor.off_since.get_or_insert_with(Instant::now);
                    } else {
                        actor.off_since = None;
                    }
                    let overdue = actor.off_since.is_some_and(|s| s.elapsed() >= Duration::from_millis(2000));
                    if err > 8.0f32.max(allowed * 2.0) || overdue {
                        unsafe {
                            engine::set_ped_position(actor.ptr, p.at, true);
                            engine::set_ped_heading(actor.ptr, p.heading);
                        }
                        pos = p.at;
                        actor.last_goal = None;
                        actor.off_since = None;
                        actor.held = None;
                        cmd_file::FOOT_SNAPS.fetch_add(1, Relaxed);
                    }
                    let err = (pos.x - p.at.x).hypot(pos.y - p.at.y);
                    // A105: not while they aim: the stand-still task would replace the aim task (c93-27: gun down).
                    let aim_holds = p.aiming && grey::AIM_HANDLER.load(Relaxed) != 0;
                    if speed < 0.3 && err <= 0.6 && !aim_holds {
                        if actor.held.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                            // A102: a crouched player's body ducks instead of standing.
                            if let Some(n) = if p.crouching { n_duck.or(n_stand_still) } else { n_stand_still } {
                                let handle = Handle(unsafe { engine::script_handle(actor.ptr) });
                                unsafe { cmd::invoke(n, Args::new().handle(handle).i32(2600), 0) };
                                cmd_file::FOOT_HOLDS.fetch_add(1, Relaxed);
                            }
                            unsafe { engine::set_ped_heading(actor.ptr, p.heading) };
                            actor.held = Some(Instant::now());
                            actor.last_goal = None;
                        }
                    } else {
                        actor.held = None;
                    }
                }
                let holding = actor.held.is_some();
                // A103 (after Cfx PR #4192, re-done here from the idea): while the player moves, the body's
                // velocity is its player's velocity plus a bounded pull towards where the player is, every
                // tick. The nav task still runs (it gives the walk), this keeps the body from trailing behind.
                if foot_vel() && foot_sync() && !holding && !p.dead && p.vehicle.is_none() && !p.jumping && !p.climbing && !actor.pinned && speed > 0.3 {
                    let (ex, ey) = (p.at.x - pos.x, p.at.y - pos.y);
                    let e = ex.hypot(ey);
                    if e < 8.0 {
                        let pull = (e * 2.0).min(3.0);
                        let (cx, cy) = if e > 0.05 { (ex / e * pull, ey / e * pull) } else { (0.0, 0.0) };
                        let vz = unsafe { engine::velocity(actor.ptr) }.map_or(0.0, |v| v.z);
                        unsafe { engine::set_velocity(actor.ptr, Vec3::new(p.velocity[0] + cx, p.velocity[1] + cy, vz)) };
                        cmd_file::VEL_DRIVES.fetch_add(1, Relaxed);
                    }
                }
                // A92 (runner only, REVIVED_GREY=aim): the aim task in place of the nav task.
                let mut grey_aim = grey::AIM.lock().ok().and_then(|a| *a);
                // A91 (opt-in, REVIVED_AIM_TASK=1): an aiming player's body walks to its goal while
                // aiming 20 m along the player's heading (a92-07: the gun task starts with this call).
                let aim_handler = grey::AIM_HANDLER.load(Relaxed);
                let mut aim_mbr: Option<f32> = None;
                let aiming_now = grey_aim.is_none() && aim_handler != 0 && p.aiming;
                if p.aiming && actor.weapon_shown != 0 && self.aim_scares.len() < 16 {
                    self.aim_scares.push((actor.ptr, pos, p.heading));
                }
                if aiming_now {
                    // A105: 20 m along the player's camera (yaw in the heading while aiming, pitch when sent).
                    let pitch = p.aim_pitch.unwrap_or(0.0);
                    let at = Vec3::new(
                        goal.x - p.heading.sin() * pitch.cos() * 20.0,
                        goal.y + p.heading.cos() * pitch.cos() * 20.0,
                        goal.z + 0.6 + pitch.sin() * 20.0,
                    );
                    // c93-27: with the goal where the body already stands the task is over at once and the gun
                    // comes down (this build has no aim-at-coord task). A standing player's body gets a goal
                    // 4 m ahead and a move ratio of 0: it never arrives, so it keeps aiming.
                    let standing = speed < 0.3;
                    if standing {
                        aim_mbr = Some(0.0);
                    }
                    let spot = standing.then(|| Vec3::new(pos.x - p.heading.sin() * 4.0, pos.y + p.heading.cos() * 4.0, pos.z));
                    grey_aim = Some((aim_handler, at, spot));
                }
                if let Some((handler, at, spot)) = grey_aim {
                    // c93-26: asked again every 0.4 s the body never got its gun up (the task starts over each
                    // time). Ask again only when the aim point or the goal has really moved, else every 3 s.
                    let moved = actor.aim_at.is_none_or(|(a, g)| a.distance(at) > 1.5 || g.distance(spot.unwrap_or(goal)) > 0.6);
                    let due = actor.last_goal.is_none_or(|(_, time)| time.elapsed() >= Duration::from_millis(if aiming_now { 3000 } else { 1000 }));
                    let settle = actor.last_goal.is_none_or(|(_, time)| time.elapsed() >= Duration::from_millis(350));
                    if due || (aiming_now && moved && settle) {
                        actor.aim_at = Some((at, spot.unwrap_or(goal)));
                        let handle = Handle(unsafe { engine::script_handle(actor.ptr) });
                        unsafe { Self::grey_aim_task(handler, handle, spot.unwrap_or(goal), at, aim_mbr.unwrap_or(p.gait.max(1.0))) };
                        actor.last_goal = Some((goal, Instant::now()));
                        grey::AIM_CALLS.fetch_add(1, Relaxed);
                    }
                } else if !holding
                    && pos.distance(goal) > 0.45
                    && actor.last_goal.is_none_or(|(last, time)| {
                        time.elapsed() >= Duration::from_millis(450)
                            && (last.distance(goal) > 0.65
                                || time.elapsed() >= Duration::from_secs(3))
                    })
                {
                    let handle = Handle(unsafe { engine::script_handle(actor.ptr) });
                    unsafe {
                        cmd::call(
                            &g::TASK_NAV_TO_COORD,
                            Args::new().handle(handle).vec3(goal).f32(p.gait),
                            0,
                        );
                    }
                    actor.last_goal = Some((goal, Instant::now()));
                    self.drives += 1;
                }
                // A78: while the player aims, or for 1.5 s after a shot, the body faces the aim heading
                // (it would otherwise face where it walks; tester, 2026-12-07).
                if p.aiming {
                    actor.aim = Some((p.heading, Instant::now() + Duration::from_millis(300)));
                }
                if let Some((h, until)) = actor.aim {
                    if Instant::now() < until {
                        // A99: only once the body is at its player; forcing the heading while the nav task
                        // was still walking it there made it walk off along the aim direction.
                        if (pos.x - p.at.x).hypot(pos.y - p.at.y) <= 1.0 {
                            unsafe { engine::set_ped_heading(actor.ptr, h) };
                            self.aim_faced += 1;
                        }
                    } else {
                        actor.aim = None;
                    }
                }
            }
        }
        let roster: Vec<_> = peers
            .iter()
            .map(|p| super::menu::Player {
                id: p.id,
                name: &p.name,
                at: self
                    .actors
                    .get(&p.id)
                    .filter(|a| a.dressed)
                    .map(|a| unsafe { engine::position(a.ptr) }),
                in_car: self.cars.get(&p.id).is_some_and(|c| c.live()),
                host: peers.iter().map(|q| q.id).min() == Some(p.id) && u32::from(p.id) < LOCAL_ID.load(Relaxed),
            })
            .collect();
        let stats = format!(
            "Peers {}   Bodies {}   Tasks {}   Freed {}   Tags {}   Alerts {}",
            roster.len(),
            self.actors.len(),
            self.drives,
            self.retired,
            self.labels.len(),
            self.alerts_shown
        );
        let view = self.trainer.view();
        self.menu.poll(
            &roster,
            if local_ok && INTERACTIVE.load(Relaxed) {
                local
            } else {
                0
            },
            &stats,
            &view,
        );
        drop(view);
        drop(roster);
        // MyVived (Phase 2): sync server resources, run built-in ClientActions and tick sandboxed client plugins
        // before `trainer_tick` so queued `MenuAction`s execute on the same frame.
        self.plugin_tick(local, local_ok, peers);
        // A137: the trainer carries out what the menu, plugins (or a test command) asked, every tick.
        if local_ok {
            self.trainer_tick(local, peers);
        }
        let marks: Vec<super::blips::BlipPeer<'_>> = peers
            .iter()
            .map(|p| super::blips::BlipPeer {
                id: p.id,
                name: &p.name,
                at: p.vehicle.as_ref().map_or(p.at, |v| Vec3::new(v.pos[0] as f32, v.pos[1] as f32, v.pos[2] as f32)),
                dead: p.dead,
                in_vehicle: p.vehicle.is_some(),
            })
            .collect();
        self.blips.sync(&marks);
        self.tags(peers);
    }

    fn tags(&mut self, peers: &[Peer]) {
        if self.movie.is_none()
            && (self.menu.open
                || !peers.is_empty()
                || peers.iter().any(|p| p.tag.is_some())
                || ALERTS.try_lock().is_ok_and(|q| !q.is_empty()))
            && self
                .ui_retry
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.ui_retry = Some(Instant::now());
            self.extent = movie_extent();
            if self.extent.is_none() {
                return;
            }
            match unsafe {
                Movie::create(
                    include_bytes!("../overlay/nametags/tags.gfx"),
                    "revived_player_tags",
                    0x7100,
                )
            } {
                Ok(m) => self.movie = Some(m),
                Err(e) => self.detail = e.into(),
            }
        }
        let Some(m) = &mut self.movie else { return };
        if !m.ready() {
            return;
        }
        if !m.on_screen() {
            if let Err(e) = m.show() {
                self.detail = e.into();
                return;
            }
        }
        if self
            .last_alert
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(4))
        {
            if let Ok(mut queue) = ALERTS.try_lock() {
                if let Some(msg) = queue.front() {
                    if m.invoke("root.joinAlert", &[Arg::Str(msg)]) == Some(true) {
                        queue.pop_front();
                        self.last_alert = Some(Instant::now());
                        self.alerts_shown += 1;
                    }
                }
            }
        }
        if self
            .last_alert
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(4))
            && m.invoke("root.joinAlert", &[Arg::Str("")]) == Some(true)
        {
            self.last_alert = None;
        }
        if self.menu_text != self.menu.text
            && m.invoke("root.debugMenu", &[Arg::Str(&self.menu.text)]) == Some(true)
        {
            self.menu_text.clone_from(&self.menu.text);
        }
        // A143: the new menu panel, sent when it changes.
        if (self.panel_shown.0 != self.menu.panel_head || self.panel_shown.1 != self.menu.panel_rows)
            && m.invoke("root.menu2", &[Arg::Str(&self.menu.panel_head), Arg::Str(&self.menu.panel_rows)]) == Some(true)
        {
            self.panel_shown = (self.menu.panel_head.clone(), self.menu.panel_rows.clone());
        }
        // A85: the top session bar (players and ping), sent only when it changes.
        let bar = session_bar(peers);
        if self.session_shown != bar.join("\n") {
            let args: Vec<Arg<'_>> = bar.iter().map(|s| Arg::Str(s)).collect();
            if m.invoke("root.sessionBar", &args) == Some(true) {
                self.session_shown = bar.join("\n");
            }
        }
        let extent = self.extent.unwrap_or([1920.0, 1080.0]);
        let mut marks: Vec<(u8, Mark)> = peers
            .iter()
            .filter(|p| !self.menu.hide_tags && self.actors.get(&p.id).is_some_and(|a| a.dressed))
            .filter_map(|p| Some((p.id, mark(p)?)))
            .collect();
        declutter(&mut marks, peers);
        self.labels.retain(|id| {
            marks.iter().any(|(m, _)| m == id)
                || m.invoke("root.playerTag", &tag_args(*id, "", "", &Mark::HIDE, extent, 0.0)) != Some(true)
        });
        for (id, mk) in &marks {
            let p = peers.iter().find(|p| p.id == *id).unwrap();
            if m.invoke("root.playerTag", &tag_args(*id, &p.name, &dist_text(p.dist), mk, extent, -p.dist)) == Some(true) {
                self.labels.insert(*id);
                self.tags += 1;
            } else {
                self.detail = "tag movie call failed".into();
            }
        }
    }
}

// The game renders embedded movies at its HUD resolution, which can be larger
// than the output window. Use the same live view extent used to create our movie.
fn movie_extent() -> Option<[f32; 2]> {
    use super::mem::{global_ptr, ptr_ok, read};
    use g::{movie_view as view, ui_scene as scene};
    let mgr = global_ptr(g::UI_SCENE_MGR as usize)?;
    let count = unsafe { read::<u32>(mgr + scene::MGR_SCENE_COUNT) }.min(256);
    let array = unsafe { read::<usize>(mgr + scene::MGR_SCENES) };
    if !ptr_ok(array) {
        return None;
    }
    (0..count).find_map(|i| unsafe {
        let s = read::<usize>(array + i as usize * 8);
        if !ptr_ok(s) {
            return None;
        }
        let v = read::<usize>(s + scene::VIEW);
        if !ptr_ok(v) {
            return None;
        }
        let size = read::<[f32; 2]>(v + view::EXTENT);
        size.iter()
            .all(|n| (1.0..=16384.0).contains(n))
            .then_some(size)
    })
}

pub fn take_menu_log() -> Option<String> {
    WORLD.get()?.try_lock().ok()?.menu.log.take()
}

/// A80 (host side): the ambient vehicles and peds near us and the players we know, nearest first, at
/// most `max`. Leaves out the local player, our car, and everything ReVIved made (bodies, their cars,
/// parked and test cars). `key` = the entity id's low 16 bits (stable while it exists).
pub fn ambient_report(max: usize) -> Vec<revived_proto::AmbientEntity> {
    let Some(mut w) = WORLD.get().and_then(|m| m.try_lock().ok()) else { return Vec::new() };
    let out = w.ambient_scan(max);
    w.ambient_reported += out.len() as u64;
    w.ambient_reports += 1;
    out
}

impl World {
    fn ambient_scan(&mut self, max: usize) -> Vec<revived_proto::AmbientEntity> {
        use revived_proto::{ambient_flags as af, AmbientEntity, AmbientKind, AMBIENT_RADIUS_M};
        let local = engine::local_ped();
        if engine::Pool::Peds.slot_of(local).is_none() {
            return Vec::new();
        }
        // SAFETY: live pool elements throughout; VIper's readers check what they dereference.
        let me = unsafe { engine::position(local) };
        let mut centres = vec![me];
        if let Ok(d) = DESIRED.lock() {
            centres.extend(d.iter().map(|p| p.at));
        }
        let near = |at: Vec3| centres.iter().map(|c| c.distance(at)).fold(f32::INFINITY, f32::min);
        let mine_car = unsafe { engine::ped_vehicle(local) };
        let ours: Vec<usize> = self
            .actors
            .values()
            .map(|a| a.ptr)
            .chain(self.cars.values().map(|c| c.ptr))
            .chain(self.parked.iter().map(|c| c.ptr))
            .chain(self.test_cars.iter().map(|c| c.ptr))
            .chain(self.amb_cars.values().map(|(c, _, _)| c.ptr))
            .chain(self.amb_parked.values().map(|(c, _, _)| c.ptr))
            .chain(self.amb_peds.values().map(|(a, _, _, _)| a.ptr))
            .chain(std::iter::once(local))
            .chain(mine_car)
            .chain(self.trainer.own_peds())
            .collect();
        let radius = AMBIENT_RADIUS_M as f32;
        let yaw_quat = |h: f32| [0.0, 0.0, (h * 0.5).sin(), (h * 0.5).cos()];
        let mut found: Vec<(f32, AmbientEntity)> = Vec::new();
        let mut driven: Vec<usize> = Vec::new();
        let mut parked_skipped = 0u32;
        let mut ped_by_key: Vec<(u16, usize)> = Vec::new();
        let send_outfits = AMBIENT_HOST.load(Relaxed) & 0x100 != 0 || self.test_ambient_echo;
        let send_peds = ambient_peds_on();
        for ped in engine::Pool::Peds.live() {
            if ours.contains(&ped) || !super::puppet::human_ped(ped) {
                continue;
            }
            let in_car = unsafe { engine::ped_vehicle(ped) };
            if let Some(car) = in_car {
                // One ped per car (its driver, as far as we can tell): reported at the car's spot so the
                // receiver seats its copy in the nearest driven car copy. Passengers stay out.
                if driven.contains(&car) || ours.contains(&car) {
                    continue;
                }
                driven.push(car);
            }
            let at = unsafe { engine::position(ped) };
            let d = near(at);
            if d.is_nan() || d > radius {
                continue;
            }
            // Ped copies are off unless REVIVED_AMBIENT_PEDS=1; unsent, they leave the report's places to cars
            // (c93-19: 25 drivers and 15 walkers pushed moving cars in and out of the 48).
            if !send_peds {
                continue;
            }
            ped_by_key.push(((unsafe { engine::entity_id(ped) } & 0xffff) as u16, ped));
            let vel = unsafe { engine::velocity(ped) }.unwrap_or(Vec3::new(0.0, 0.0, 0.0));
            let dead = unsafe { engine::death_state(ped) } >= g::death_state::DYING;
            // Traffic first (cars and their drivers), then walkers: 48 entries go to the most visible.
            let rank = if in_car.is_some() { d } else { d + 1000.0 };
            found.push((
                rank,
                AmbientEntity {
                    key: (unsafe { engine::entity_id(ped) } & 0xffff) as u16,
                    kind: AmbientKind::Ped,
                    model: unsafe { engine::model_of(ped) } as u32,
                    pos: [at.x as f64, at.y as f64, at.z as f64],
                    rot: {
                        // A109: what the ped is doing rides in the two quaternion slots a yaw never uses
                        // (see `ped_act`), as whole numbers so the server's finite check passes.
                        let q = yaw_quat(unsafe { engine::heading(ped) });
                        let (a, b) = if in_car.is_some() || dead { (0.0, 0.0) } else { self.ped_act_of(ped) };
                        [a, b, q[2], q[3]]
                    },
                    vel: [vel.x, vel.y, vel.z],
                    flags: if dead { af::DEAD } else { 0 },
                },
            ));
        }
        for car in engine::Pool::Vehicles.live() {
            if ours.contains(&car) {
                continue;
            }
            let at = unsafe { engine::position(car) };
            let d = near(at);
            if d.is_nan() || d > radius {
                continue;
            }
            let vel = unsafe { engine::velocity(car) }.unwrap_or(Vec3::new(0.0, 0.0, 0.0));
            // Parked cars are placed the same on every PC (a70-08) and there are ~200 of them within
            // 150 m (a80-01): report only traffic, i.e. driven or moving cars.
            let is_driven = driven.contains(&car);
            if !is_driven && vel.x * vel.x + vel.y * vel.y + vel.z * vel.z < 0.25 {
                parked_skipped += 1;
                // A101 (c93-12: parked cars differ between two games in model and place): the nearest ones
                // go out too, after traffic and before walkers, flagged PARKED.
                if ambient_parked_on() && d <= 90.0 {
                    found.push((
                        d + 300.0,
                        AmbientEntity {
                            key: (unsafe { engine::entity_id(car) } & 0xffff) as u16,
                            kind: AmbientKind::Vehicle,
                            model: unsafe { engine::model_of(car) } as u32,
                            pos: [at.x as f64, at.y as f64, at.z as f64],
                            rot: veh_preset_pack(yaw_quat(unsafe { engine::heading(car) }), veh_preset(car)),
                            vel: [0.0, 0.0, 0.0],
                            flags: AMB_PARKED,
                        },
                    ));
                }
                continue;
            }
            found.push((
                d,
                AmbientEntity {
                    key: (unsafe { engine::entity_id(car) } & 0xffff) as u16,
                    kind: AmbientKind::Vehicle,
                    model: unsafe { engine::model_of(car) } as u32,
                    pos: [at.x as f64, at.y as f64, at.z as f64],
                    rot: veh_preset_pack(yaw_quat(unsafe { engine::heading(car) }), veh_preset(car)),
                    vel: [vel.x, vel.y, vel.z],
                    flags: if is_driven { af::DRIVEN } else { 0 },
                },
            ));
        }
        // Stickiness: entities in the last report rank 20 m nearer, so the 48 don't flip back and forth at
        // the edge (a80-08..12: copies made and removed over and over).
        for (rank, e) in found.iter_mut() {
            if self.amb_last_keys.contains(&(e.kind as u8, e.key)) {
                *rank -= if e.flags & AMB_PARKED != 0 { 60.0 } else { 20.0 };
            }
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        // A101: parked cars never move, so they don't need every report. Traffic, drivers and walkers take
        // up to max-16 places; the rest go to parked cars in turn (nearest first, a moving window), so all
        // of them within 90 m reach the others every second or so instead of only the nearest ~30.
        {
            let (parked, mut rest): (Vec<_>, Vec<_>) = found.into_iter().partition(|(_, e)| e.kind == AmbientKind::Vehicle && e.flags & AMB_PARKED != 0);
            rest.truncate(max.saturating_sub(16));
            let room = max.saturating_sub(rest.len());
            if !parked.is_empty() && room > 0 {
                let start = self.park_cursor % parked.len();
                let take = room.min(parked.len());
                rest.extend((0..take).map(|i| parked[(start + i) % parked.len()]));
                self.park_cursor = (start + take) % parked.len();
            }
            found = rest;
        }
        self.amb_last_keys = found.iter().take(max).map(|(_, e)| (e.kind as u8, e.key)).collect();
        // A110: copies of our peds that died on another player's screen: the ped dies here too (and is then
        // reported dead to everyone).
        let fresh: Vec<(u16, u8)> = super::AMBIENT_KILLS_IN.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        let now = Instant::now();
        self.amb_kill_wait.extend(fresh.into_iter().map(|(k, h)| (k, h, now)));
        // A ped too simplified to take it yet (no health or task component) is tried again for 30 s: the
        // title gives a ped its full set when a player comes near.
        let kills: Vec<(u16, u8, Instant)> = std::mem::take(&mut self.amb_kill_wait);
        let n_ko = self.native(N_TASK_KNOCKED_OUT);
        let n_force = self.native(N_FORCE_PED_DEATH);
        let mut hits_in: Vec<(u16, usize, f32)> = Vec::new();
        for (key, how, since) in kills {
            if let Some(ptr) = ped_by_key.iter().find(|(k, _)| *k == key).map(|(_, p)| *p) {
                unsafe {
                    if engine::death_state(ptr) >= g::death_state::DYING {
                        continue;
                    }
                    if how == 3 {
                        // P4.7 (0.0.87): a joiner threatens this ped with a gun: it gives in to the armed body
                        // nearest to it (the report names no player), as it would to our own gun. c93-121: 9 sent,
                        // none applied: 0.0.89 takes the nearest body when none shows a weapon, and counts why.
                        NPC_THREATS_IN.fetch_add(1, Relaxed);
                        if ped_has_tasks(ptr) {
                            let at = engine::position(ptr);
                            let near = |armed: bool| {
                                self.actors
                                    .values()
                                    .filter(|b| b.live() && (!armed || b.weapon_shown != 0))
                                    .map(|b| (engine::position(b.ptr).distance(at), b.ptr))
                                    .filter(|(d, _)| *d < 25.0)
                                    .min_by(|a, b| a.0.total_cmp(&b.0))
                            };
                            let threat = near(true).or_else(|| near(false));
                            if threat.is_none() {
                                NPC_THREATS_NO_BODY.fetch_add(1, Relaxed);
                            }
                            let intimidated = self.native(N_IS_PED_INTIMIDATED).is_some_and(|n| cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(ptr))), 1).bool());
                            if intimidated {
                                NPC_THREATS_ALREADY.fetch_add(1, Relaxed);
                            }
                            if let (Some((_, body)), Some(n), false) = (threat, self.native(N_TASK_INTIMIDATED), intimidated) {
                                cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(ptr))).handle(Handle(engine::script_handle(body))).i32(0).bool(false).bool(false).bool(false).bool(false).bool(false), 1);
                                NPC_THREATS_APPLIED.fetch_add(1, Relaxed);
                            }
                        }
                        continue;
                    }
                    if how >= 0x80 {
                        // A119: a hit, not a death: handled below (a ped without health yet is left out;
                        // the copy's death, if it comes, is reported on its own).
                        hits_in.push((key, ptr, f32::from(how & 0x7f) * 2.0));
                        continue;
                    }
                    // c93-64: a ped without the health component (most of them) cannot be set to 0; it gets
                    // a deadly bullet instead, once a second until it is dying.
                    if how == 1 && !ped_has_health(ptr) && since.elapsed() < Duration::from_secs(30) {
                        if self.amb_kill_shot.get(&key).is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                            self.amb_kill_shot.insert(key, Instant::now());
                            hits_in.push((key, ptr, 1000.0));
                        }
                        self.amb_kill_wait.push((key, how, since));
                        continue;
                    }
                    if !(if how == 2 { ped_has_tasks(ptr) } else { ped_has_health(ptr) }) {
                        if since.elapsed() < Duration::from_secs(30) {
                            self.amb_kill_wait.push((key, how, since));
                        } else {
                            NPC_KILLS_DROPPED.fetch_add(1, Relaxed);
                        }
                        continue;
                    }
                    if how == 2 {
                        // Went down on another screen: knocked out here (the title's task; it reads the ped's
                        // task component without a check, so only for a ped that has one).
                        if let (Some(n), true) = (n_ko, ped_has_tasks(ptr)) {
                            cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(ptr))).i32(KO_MS).bool(false), 0);
                            NPC_KOS_APPLIED.fetch_add(1, Relaxed);
                        }
                    } else if kill_npc(ptr, n_force) {
                        NPC_KILLS_APPLIED.fetch_add(1, Relaxed);
                    }
                }
            }
        }
        // A119: a follower's shot hit its copy of one of our peds. The copy stands a little off from the
        // original (it trails it by a few tenths of a metre to a few metres), so the same shot played here
        // from the shooter's body misses: the tester, 2026-12-08: "it isn't ever shot on host's PC". The
        // follower reports the damage its copy took; here a bullet with that damage is fired into the
        // original from one metre away on the shooter's side, owned by the shooter's body (so the title
        // makes the ped react to that player: blood, flinch, flight or fight). 300 ms later a ped whose
        // health did not drop by at least half of that is set to it (or killed at 0).
        if !hits_in.is_empty() || !self.amb_hit_check.is_empty() {
            let n_bullet = self.native(N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY);
            for (key, ptr, dmg) in hits_in {
                NPC_HITS_IN.fetch_add(1, Relaxed);
                // SAFETY: a live pool ped with a health component (checked where the hit was read).
                unsafe {
                    let at = engine::position(ptr);
                    let has_health = ped_has_health(ptr);
                    let before = if has_health { engine::health_and_max(ptr).0 } else { -1.0 };
                    // The shooter: the armed remote body nearest to the ped (the report names no player).
                    let shooter = self
                        .actors
                        .values()
                        .filter(|b| b.live() && b.weapon_shown != 0)
                        .map(|b| (engine::position(b.ptr).distance(at), b.ptr, b.weapon_shown))
                        .min_by(|x, y| x.0.total_cmp(&y.0));
                    if let (Some(f), Some((d, body, weapon))) = (n_bullet, shooter) {
                        let sp = engine::position(body);
                        let k = 1.0 / d.max(0.5);
                        let from = Vec3::new(at.x + (sp.x - at.x) * k, at.y + (sp.y - at.y) * k, at.z + 0.35);
                        let to = Vec3::new(at.x, at.y, at.z + 0.3);
                        let hb = Handle(engine::script_handle(body));
                        cmd::invoke(
                            f,
                            Args::new().vec3(from).vec3(to).i32(dmg as i32).bool(true).u32(weapon).handle(hb).bool(true).f32(-1.0).bool(false).handle(hb).handle(Handle::NONE),
                            0,
                        );
                        NPC_HITS_BULLET.fetch_add(1, Relaxed);
                    }
                    self.amb_hit_check.push((key, before, dmg, Instant::now()));
                    *NPC_HIT_LAST.lock().unwrap_or_else(|e| e.into_inner()) = format!("#{key:04x} health {before:.0} damage {dmg:.0}");
                }
            }
            let checks = std::mem::take(&mut self.amb_hit_check);
            for (key, before, dmg, at) in checks {
                if at.elapsed() < Duration::from_millis(300) {
                    self.amb_hit_check.push((key, before, dmg, at));
                    continue;
                }
                let Some(ptr) = ped_by_key.iter().find(|(k, _)| *k == key).map(|(_, p)| *p) else { continue };
                // SAFETY: a live pool ped; health is only written with its component present.
                unsafe {
                    if engine::death_state(ptr) >= g::death_state::DYING {
                        NPC_HITS_LANDED.fetch_add(1, Relaxed);
                        continue;
                    }
                    if before < 0.0 || !ped_has_health(ptr) {
                        // No health to read: the title's damage record says whether a remote body's bullet
                        // reached it.
                        NPC_HITS_DROPPED.fetch_add(1, Relaxed);
                        if let (Some(nh), true) = (self.native(N_HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY), ped_comp(4, ptr)) {
                            let hp = Handle(engine::script_handle(ptr));
                            let by = self.actors.values().filter(|b| b.live() && ped_comp(4, b.ptr)).any(|b| {
                                cmd::invoke(nh, Args::new().handle(hp).handle(Handle(engine::script_handle(b.ptr))).bool(true).bool(false), 1).bool()
                            });
                            if by {
                                NPC_HITS_RECORDED.fetch_add(1, Relaxed);
                            }
                        }
                        continue;
                    }
                    let (now_h, _) = engine::health_and_max(ptr);
                    if now_h <= before - dmg * 0.5 {
                        NPC_HITS_LANDED.fetch_add(1, Relaxed);
                    } else if before - dmg <= 1.0 {
                        kill_npc(ptr, n_force);
                        NPC_HITS_FORCED.fetch_add(1, Relaxed);
                    } else {
                        set_health(ptr, before - dmg);
                        NPC_HITS_FORCED.fetch_add(1, Relaxed);
                    }
                }
            }
        }
        // A80/B111: the host sends each reported ped's outfit (4 first captures per scan at most).
        // A115 (0.0.64): and again when it changes. Until 0.0.63 a ped was captured once, the moment it was
        // first reported; the tester saw copies with accessories and no body, or no clothes at all. A ped
        // the title has just made is still being dressed: a list of under 10 items is held back for up to
        // 12 s (the title's own peds wear 29-52), and every ped is read again every 6 s (2 per scan); a
        // different list goes out again and the followers dress their copy anew.
        if send_outfits {
            let (mut captured, mut rechecked) = (0, 0);
            let now = Instant::now();
            let keys: BTreeSet<u16> = found.iter().take(max).filter(|(_, e)| e.kind == AmbientKind::Ped).map(|(_, e)| e.key).collect();
            self.amb_outfit_state.retain(|k, _| keys.contains(k));
            for (_, e) in found.iter().take(max) {
                if e.kind != AmbientKind::Ped {
                    continue;
                }
                let state = self.amb_outfit_state.get(&e.key).copied();
                let first = !self.amb_outfit_sent.contains(&e.key);
                let due = match state {
                    None => captured < 4,
                    Some((_, at, _)) if first => captured < 4 && now.duration_since(at) >= Duration::from_millis(1500),
                    Some((_, at, _)) => rechecked < 2 && now.duration_since(at) >= Duration::from_secs(6),
                };
                if !due {
                    continue;
                }
                let Some(ptr) = ped_by_key.iter().find(|(k, _)| *k == e.key).map(|(_, p)| *p) else { continue };
                if first { captured += 1 } else { rechecked += 1 }
                let items = unsafe { read_outfit(ptr) }.unwrap_or_default();
                let fold = outfit_fold(&items);
                let since = state.map_or(now, |(_, _, since)| since);
                self.amb_outfit_state.insert(e.key, (fold, now, since));
                // With an asset reference the list is complete enough (the copy is dressed from the asset);
                // without one, a list of under 10 items is a ped the title is still dressing.
                let (its, _, refs) = outfit_unpack(&items);
                let thin = refs.is_empty() && its.len() < 10 && now.duration_since(since) < Duration::from_secs(12);
                if items.is_empty() || thin || (!first && state.is_some_and(|(f, _, _)| f == fold)) {
                    continue;
                }
                if let Ok(mut q) = super::AMBIENT_OUTFITS_OUT.lock() {
                    if q.len() < 64 {
                        q.push((e.key, items));
                        self.amb_outfit_sent.insert(e.key);
                        if !first {
                            OUTFITS_RESENT.fetch_add(1, Relaxed);
                        }
                    }
                }
            }
        }
        let (cars, peds) = found.iter().fold((0, 0), |(c, p), (_, e)| if e.kind == AmbientKind::Vehicle { (c + 1, p) } else { (c, p + 1) });
        let moving = found.iter().filter(|(_, e)| e.vel.iter().map(|v| v * v).sum::<f32>() > 1.0).count();
        self.ambient_seen = format!("cars={cars} peds={peds} moving={moving} driven={} parked_skipped={parked_skipped}", driven.len());
        found.into_iter().take(max).map(|(_, e)| e).collect()
    }

    /// A80 receiver, peds: create the host's on-foot peds (at most 16, model streamed in first), walk them
    /// to the host's position with the bodies' nav task, warp when > 8 m off, kill when DEAD, remove
    /// ~1.5 s after the host stops sending them.
    /// P4.7 (0.0.87, tester 2026-12-09: "when client threatened guard and teller they just walked out"): a
    /// joiner who points a gun at a copy of the host's ped tells the host (AmbientKill, how 3), at most once a
    /// second per ped; the host's own ped then gives in to that player, and every copy follows it as for the
    /// host's own threats.
    /// 0.0.88 (tester 2026-12-09: "client got beat to death and shot to death on their screen by the duplicate npcs
    /// and none of that happened for host ... make an npc cleanup that runs every so often that validates"):
    /// twice a second, a copy that fights here (in combat with us, in a melee or shooting) while the host's ped is
    /// not in combat (no AmbientCombat entry for it) is stopped: its tasks are cleared and it is driven as the
    /// host's ped again on the next tick.
    fn rogue_copy_tick(&mut self) {
        if self.rogue_at.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.rogue_at = Some(Instant::now());
        let (Some(n_combat), Some(n_melee), Some(n_shoot), Some(n_clear)) =
            (self.native(N_IS_PED_IN_COMBAT), self.native(N_IS_PED_IN_MELEE_COMBAT), self.native(N_IS_PED_SHOOTING_D), self.native(N_CLEAR_PED_TASKS_D))
        else {
            return;
        };
        let me = Handle(unsafe { engine::script_handle(engine::local_ped()) });
        let copies: Vec<(u16, usize)> = self.amb_peds.iter().filter(|(k, (a, _, _, _))| a.live() && !self.amb_combat.contains_key(k)).map(|(k, (a, _, _, _))| (*k, a.ptr)).collect();
        // P4.7 (0.0.90): our hidden store staff (shadows) are our own store's peds and react to our gun (the tester,
        // c93-123/124: "guard apeared on client screen that wasnt on host screen"). Kept hidden and walked through
        // every half second, stopped like a rogue copy, and deleted once one leaves its copy's spot.
        let mut strayed = Vec::new();
        let (n_vis, n_col) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION));
        for (k, (p, g)) in &self.shadow {
            if engine::Pool::Peds.slot_of(*p) != Some(*g) {
                continue;
            }
            let Some(copy) = self.amb_peds.get(k).filter(|(a, _, _, _)| a.live()).map(|(a, _, _, _)| a.ptr) else { continue };
            // SAFETY: live pool peds.
            unsafe {
                if engine::position(*p).distance(engine::position(copy)) > 2.5 {
                    strayed.push(*k);
                    continue;
                }
                if let (Some(n_vis), Some(n_col)) = (n_vis, n_col) {
                    let h = Handle(engine::script_handle(*p));
                    cmd::invoke(n_vis, Args::new().handle(h).bool(false), 0);
                    cmd::invoke(n_col, Args::new().handle(h).bool(false).bool(false), 0);
                }
            }
        }
        // c93-125: game 1, a follower since the other took the store over, deleted 3 shadows that had walked off
        // and stopped 20 s later in the title's own thread (image+0xcfc28d; the tester: "non area owner crashed").
        // Store staff belong to the store's script; one that walks off is kept hidden, never deleted.
        for k in strayed {
            if let Some((p, _)) = self.shadow.get(&k).copied() {
                if let (Some(n_vis), Some(n_col)) = (n_vis, n_col) {
                    // SAFETY: a live pool ped (checked above).
                    unsafe {
                        let h = Handle(engine::script_handle(p));
                        cmd::invoke(n_vis, Args::new().handle(h).bool(false), 0);
                        cmd::invoke(n_col, Args::new().handle(h).bool(false).bool(false), 0);
                    }
                }
                if self.strayed.insert(p) {
                    SHADOWS_STRAYED.fetch_add(1, Relaxed);
                }
            }
        }
        let shadows: Vec<(u16, usize)> = self.shadow.iter().filter(|(_, (p, g))| engine::Pool::Peds.slot_of(*p) == Some(*g)).map(|(k, (p, _))| (*k, *p)).collect();
        for (_, p) in copies.into_iter().chain(shadows) {
            // SAFETY: live copies; queries read the task component, checked first.
            unsafe {
                if !ped_has_tasks(p) || engine::death_state(p) != 0 {
                    continue;
                }
                let h = Handle(engine::script_handle(p));
                let rogue = cmd::invoke(n_combat, Args::new().handle(h).handle(me), 1).bool()
                    || cmd::invoke(n_melee, Args::new().handle(h), 1).bool()
                    || cmd::invoke(n_shoot, Args::new().handle(h), 1).bool();
                if rogue {
                    cmd::invoke(n_clear, Args::new().handle(h), 0);
                    ROGUE_COPIES.fetch_add(1, Relaxed);
                }
            }
        }
    }

    fn threat_tick(&mut self) {
        let Some(n_aim) = self.native(N_GET_ENTITY_PLAYER_IS_FREE_AIMING_AT) else { return };
        let mut out = [0u64; 2];
        // SAFETY: (player 0, Entity* out) -> bool; the out buffer is a 16-byte handle.
        let aimed = unsafe { cmd::invoke(n_aim, Args::new().i32(0).ptr(out.as_mut_ptr()), 1).bool() };
        if !aimed || out == [0, 0] || super::LOCAL_WEAPON.load(Relaxed) & 0xffff_ffff == 0 {
            return;
        }
        // c93-124: our hidden own clerk (a shadow) stands exactly where its copy does, and the aim found it, not
        // the copy (threats_sent=0): a shadow stands for its copy's key.
        let Some(key) = self
            .amb_peds
            .iter()
            .find(|(_, (a, _, _, _))| a.live() && unsafe { engine::script_handle(a.ptr) }[0] == out[0])
            .map(|(k, _)| *k)
            .or_else(|| {
                self.shadow
                    .iter()
                    .find(|(_, (p, g))| engine::Pool::Peds.slot_of(*p) == Some(*g) && unsafe { engine::script_handle(*p) }[0] == out[0])
                    .map(|(k, _)| *k)
            })
        else {
            return;
        };
        if self.threat_sent.get(&key).is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.threat_sent.insert(key, Instant::now());
        self.threat_sent.retain(|_, t| t.elapsed() < Duration::from_secs(10));
        // P4.7 (0.0.90): a copy our own store ped stands under is store staff. A store's hold-up runs in its own
        // script for its own game's player only (the tester: on another player's host the staff "just cower and
        // dont behave like theyre being robbed"), so we ask to host the area (how 4): our staff come back and our
        // game runs the robbery. Once every 3 s; the plain threat (3) meanwhile, in case the server is older.
        // c93-123: the joiner had come in as a host and then followed, so its own clerk had become the copy (A118
        // claim) and there was no shadow: a claimed copy is our own store ped too. A copy standing in a scenario
        // (a clerk at the counter, a guard at the door) is taken as staff as well.
        self.claimed_keys.retain(|k| self.amb_peds.contains_key(k));
        let staff = self.shadow.get(&key).is_some_and(|(p, g)| engine::Pool::Peds.slot_of(*p) == Some(*g))
            || self.claimed_keys.contains(&key)
            || self.amb_ped_scn.contains_key(&key);
        let shadowed = rob_takeover_on() && staff;
        let rob = shadowed && self.rob_sent.is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        if let Ok(mut q) = super::AMBIENT_KILLS_OUT.lock() {
            if rob {
                q.push((key, 4));
            }
            if !shadowed || !rob {
                q.push((key, 3));
            }
        }
        if rob {
            self.rob_sent = Some(Instant::now());
            ROB_ASKED.fetch_add(1, Relaxed);
        }
        NPC_THREATS_SENT.fetch_add(1, Relaxed);
    }

    fn ambient_peds_tick(&mut self, suppress: bool) {
        let active = (suppress || self.test_ambient_echo) && !TEST_AMBIENT_OFF.load(Relaxed);
        let now = Instant::now();
        let incoming = std::mem::take(&mut self.amb_ped_in);
        if active {
            for e in incoming {
                if let Some(slot) = self.amb_peds.get_mut(&e.key) {
                    slot.1 = e;
                    slot.2 = now;
                    continue;
                }
                // Walkers up to 16; drivers (reported at a driven car copy's spot) always get a copy, up
                // to 16 more, so cars aren't left empty (a80-11: 1-3 of ~8 driven cars had one).
                let at0 = Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32);
                let is_driver = self
                    .amb_cars
                    .values()
                    .any(|(_, c, _)| c.flags & revived_proto::ambient_flags::DRIVEN != 0 && Vec3::new(c.pos[0] as f32, c.pos[1] as f32, c.pos[2] as f32).distance(at0) < 3.0);
                // 0.0.58: 40 walkers (was 16) and up to 64 with drivers (was 32): the tester saw NPCs on the
                // host's screen that the other players did not have; the server now relays up to 60 per player.
                // 0.0.63: 60 walkers and up to 88 with drivers (40 and 64 before): with the server no longer
                // losing a ped that shares its key with a vehicle, the host's 62-66 peds on foot within 100 m
                // (c93-48) fit; the server relays up to 96 per player.
                if self.amb_peds.len() >= if is_driver { 88 } else { 60 } {
                    continue;
                }
                // A118: just after we stopped hosting, our own ped that this one is (same model, within 3 m,
                // in a car or not as the host's is) becomes the copy: nothing disappears and comes back.
                if self.claim_until.is_some_and(|t| now < t) && !self.amb_swap.contains_key(&e.key) {
                    if let Some(actor) = self.claim_ped(e.model, at0, is_driver, now) {
                        self.claimed_keys.insert(e.key);
                        self.amb_peds.insert(e.key, (actor, e, now, None));
                        PEDS_CLAIMED.fetch_add(1, Relaxed);
                        continue;
                    }
                    if let Some((ptr, generation)) = self.swap_candidate.take() {
                        self.amb_swap.insert(e.key, (ptr, generation, now));
                    }
                }
                // A117 (0.0.86): our own ped of the same model on the host's ped's spot (store staff both games
                // made the same way) becomes its copy, any time: one clerk, and our game's own scripts keep it.
                if staff_claim_on() && !self.amb_swap.contains_key(&e.key) {
                    let taken: Vec<usize> = self.actors.values().map(|a| a.ptr).chain(self.amb_peds.values().map(|(a, _, _, _)| a.ptr)).collect();
                    let local = engine::local_ped();
                    // SAFETY: live pool peds; plain reads.
                    let near = unsafe {
                        engine::Pool::Peds
                            .live()
                            .into_iter()
                            .filter(|p| *p != local && !taken.contains(p) && super::puppet::human_ped(*p) && engine::model_of(*p) as u32 == e.model && engine::ped_vehicle(*p).is_none())
                            .map(|p| (engine::position(p).distance(at0), p))
                            .filter(|(d, _)| *d < 2.5)
                            .min_by(|a, b| a.0.total_cmp(&b.0))
                    };
                    if let Some((_, own)) = near {
                        if unsafe { ped_claimable(own) } && !is_driver {
                            {
                                let actor = self.claim_ped(e.model, at0, false, now).filter(|a| a.ptr == own);
                                self.swap_candidate = None;
                                if let Some(a) = actor {
                                    self.undeletable.remove(&a.ptr);
                                    self.delete_tried.remove(&a.ptr);
                                    if self.staff_hidden.remove(&a.ptr) {
                                        if let (Some(n_vis), Some(n_col)) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION)) {
                                            // SAFETY: a live pool ped.
                                            unsafe {
                                                let h = Handle(engine::script_handle(a.ptr));
                                                cmd::invoke(n_vis, Args::new().handle(h).bool(true), 0);
                                                cmd::invoke(n_col, Args::new().handle(h).bool(true).bool(false), 0);
                                            }
                                        }
                                    }
                                    self.amb_peds.insert(e.key, (a, e, now, None));
                                    STAFF_CLAIMED.fetch_add(1, Relaxed);
                                    continue;
                                }
                            }
                        }
                    }
                }
                let req_id = 150 + (e.key % 40) as u8;
                let Some(full) = self.models.resolve(e.model) else { continue };
                let Some(hash) = self.models.ready(full, req_id) else { continue };
                let Some(model) = engine::lookup_model(hash) else { continue };
                let at = Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32);
                let ptr = engine::create_ped(model.id, at, ped_yaw(&e));
                self.models.done(req_id);
                if let Some(generation) = engine::Pool::Peds.slot_of(ptr).filter(|_| ptr != engine::local_ped()) {
                    let mut actor = Actor {
                        ptr,
                        generation,
                        outfit: None,
                        outfit_applied: None,
                        origin: at,
                        last_goal: None,
                        off_since: None,
                            high_since: Some(now), // A110: on a ped copy, when it was made
                            high_fixed: None,
                            pinned: false,
                            was_jump: false,
                            was_climb: false,
                            arm_check: None,
                            arm_retries: 0,
                            aim_at: None,
                        held: None,
                        dressed: false,
                        killed: None,
                        own_outfit: false,
                        weapon_shown: 0,
                        arming: None,
                        ammo_seen: None,
                        health_seen: None,
                        aim: None,
                    };
                    // Created peds come undressed (a80-09: 0 outfit items vs 45-57 on real peds): dress it
                    // in the host's capture of this ped when it has arrived (B111).
                    if let Some(items) = super::AMBIENT_OUTFITS_IN.lock().ok().and_then(|m| m.get(&e.key).cloned()) {
                        actor.stream_items(&items);
                    }
                    self.amb_peds.insert(e.key, (actor, e, now, None));
                    self.amb_peds_made += 1;
                }
            }
        }
        let stale: Vec<u16> = self
            .amb_peds
            .iter()
            .filter(|(_, (a, _, seen, _))| !active || !a.live() || seen.elapsed() > Duration::from_millis(1500))
            .map(|(k, _)| *k)
            .collect();
        for k in stale {
            if let Some((mut a, _, _, _)) = self.amb_peds.remove(&k) {
                a.release_outfit();
                if a.live() {
                    unsafe { engine::delete_ped(a.ptr) };
                }
                self.amb_gone += 1;
            }
        }
        // Outfits that arrive after the ped was made, and dressing in progress.
        let outfits = super::AMBIENT_OUTFITS_IN.lock().map(|m| m.clone()).unwrap_or_default();
        self.amb_outfit_worn.retain(|k, _| self.amb_peds.contains_key(k));
        self.amb_preset.retain(|k, _| self.amb_peds.contains_key(k));
        let preset_mode = outfit_preset_mode();
        let me_at = unsafe { engine::position(engine::local_ped()) };
        for (k, (a, _, _, _)) in self.amb_peds.iter_mut() {
            // A115: first the outfit asset the original was dressed from (its body and base clothes), the
            // way the title dresses a ped it has just made: stream the 12-byte reference, wait until it is
            // loaded, apply it. Then (mode 1, or odd keys in the A/B mode) the loose items on top.
            let mut items_too = true;
            if preset_mode != 0 {
                let host_ref = outfits.get(k).and_then(|l| outfit_unpack(l).2.first().copied());
                // No asset from the host (its ped is far from its player and has no body yet: c93-55, 10-23
                // of its 60-68 peds within 100 m) but the copy is near us and has waited 2.5 s: an outfit of
                // its model picked the way the title picks one for a new ped, until the host's arrives.
                let provisional = host_ref.is_none()
                    && !a.dressed
                    && a.high_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(2500))
                    && unsafe { engine::position(a.ptr) }.distance(me_at) < 75.0;
                let r = host_ref.or_else(|| self.amb_preset.get(k).map(|s| s.0)).or_else(|| {
                    // SAFETY: the title's own builder, with the ped's model hash.
                    provisional.then(|| unsafe { preset_default(engine::model_of(a.ptr)) }).flatten().inspect(|_| {
                        PRESETS_PROVISIONAL.fetch_add(1, Relaxed);
                    })
                });
                if let Some(r) = r {
                    let st = self.amb_preset.get(k).copied().filter(|(q, _, _)| *q == r);
                    items_too = preset_mode == 1 || (preset_mode == 2 && k % 2 == 1);
                    match st {
                        None => {
                            // SAFETY: the title's own call (as its script outfit request makes it).
                            let ok = unsafe { preset_stream(r) };
                            self.amb_preset.insert(*k, (r, Instant::now(), if ok { 0 } else { 2 }));
                            PRESETS_STREAMED.fetch_add(ok as u64, Relaxed);
                            continue;
                        }
                        Some((_, since, 0)) => {
                            let (lo, hi) = (r[0] as u64 | (r[1] as u64) << 32, r[2] as u64);
                            // SAFETY: a live ped of ours; both commands as `dress` uses them.
                            unsafe {
                                if cmd::call(&g::OUTFIT_REQUEST_IS_LOADED, Args::new().u64(lo).u64(hi), 1).bool() {
                                    let ok = cmd::call(&g::PED_APPLY_OUTFIT_REQUEST, Args::new().handle(Handle(engine::script_handle(a.ptr))).u64(lo).u64(hi).bool(false), 1).bool();
                                    self.amb_preset.insert(*k, (r, since, if ok { 1 } else { 2 }));
                                    PRESETS_APPLIED.fetch_add(ok as u64, Relaxed);
                                    if ok && !items_too && !a.dressed {
                                        a.dressed = true;
                                        self.amb_outfits_dressed += 1;
                                    }
                                } else if since.elapsed() > Duration::from_secs(15) {
                                    self.amb_preset.insert(*k, (r, since, 2));
                                    PRESETS_GAVE_UP.fetch_add(1, Relaxed);
                                }
                            }
                            continue;
                        }
                        // Applied: the items follow where the mode says so. Given up: the items alone.
                        Some((_, _, 1)) => {}
                        Some(_) => items_too = true,
                    }
                }
            }
            if !items_too {
                continue;
            }
            if a.outfit.is_none() {
                if let Some(items) = outfits.get(k) {
                    // Not dressed yet (or the last try did not take), or the host sent a different list
                    // since (A115: the original was still being dressed when it was first captured).
                    let fold = outfit_fold(items);
                    let changed = self.amb_outfit_worn.get(k).is_some_and(|f| *f != fold);
                    if !a.dressed || changed {
                        if a.dressed && changed {
                            OUTFITS_REDRESSED.fetch_add(1, Relaxed);
                        }
                        a.stream_items(items);
                        self.amb_outfit_worn.insert(*k, fold);
                    }
                }
            }
            let was = a.dressed;
            a.dress();
            if a.dressed && !was {
                self.amb_outfits_dressed += 1;
            }
        }
        // A115: a created ped comes without clothes and its outfit takes a moment to stream. Until it is
        // dressed the copy is not drawn, so nobody sees an undressed NPC (the title draws such a ped as a
        // bare low-detail model: the tester's "just loaded as a LOD model"). 4 s at most until 0.0.63.
        if let Some(n) = self.native(N_SET_ENTITY_VISIBLE) {
            for (k, (a, _, _, _)) in self.amb_peds.iter_mut() {
                // 0.0.64: for as long as it is undressed and within 75 m of us (further off the title draws
                // its own peds without a body too); every copy that near gets an outfit within seconds.
                // 0.0.65: and while our own ped it will replace still stands in for it (A118).
                let hide = !a.dressed && (self.amb_swap.contains_key(k) || unsafe { engine::position(a.ptr) }.distance(me_at) < 75.0);
                if hide != a.pinned {
                    // `pinned` is unused on ped copies: here it records "hidden".
                    a.pinned = hide;
                    unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(a.ptr))).bool(!hide), 0) };
                    if hide {
                        HIDDEN_UNDRESSED.fetch_add(1, Relaxed);
                    }
                }
            }
        }
        // A118: a copy that is dressed takes the place of the own ped it was paired with: put on that ped's
        // spot, facing its way, and the ped is removed in the same tick. A pair ends without that when the
        // copy or the ped is gone, or after 20 s (the ped is then cleared like any other of ours).
        if !self.amb_swap.is_empty() {
            let mut over: Vec<u16> = Vec::new();
            for (k, (ptr, generation, since)) in self.amb_swap.iter() {
                let live = engine::Pool::Peds.slot_of(*ptr) == Some(*generation);
                match self.amb_peds.get(k) {
                    Some((a, _, _, _)) if a.live() && a.dressed => {
                        // SAFETY: both peds are live pool peds (checked above); plain position writes.
                        unsafe {
                            if live && engine::ped_vehicle(*ptr).is_none() {
                                let (at, h) = (engine::position(*ptr), engine::heading(*ptr));
                                if at.distance(me_at) > 1.2 && at.distance(engine::position(a.ptr)) < 12.0 {
                                    engine::set_entity_position(a.ptr, at, true);
                                    engine::set_entity_heading(a.ptr, h);
                                }
                                engine::delete_ped(*ptr);
                                PEDS_SWAPPED.fetch_add(1, Relaxed);
                            }
                        }
                        over.push(*k);
                    }
                    Some(_) if live && since.elapsed() < Duration::from_secs(20) => {}
                    _ => {
                        PEDS_SWAP_LOST.fetch_add(1, Relaxed);
                        over.push(*k);
                    }
                }
            }
            for k in over {
                self.amb_swap.remove(&k);
            }
        }
        // Diagnostic every 5 s: outfit items on our copies vs on real peds nearby (is a created ped dressed?).
        if self.amb_outfit_last.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) && !self.amb_peds.is_empty() {
            self.amb_outfit_last = Some(Instant::now());
            let copies: Vec<usize> = self.amb_peds.values().map(|v| v.0.ptr).take(4).collect();
            let skip: Vec<usize> = self.amb_peds.values().map(|v| v.0.ptr).chain(self.actors.values().map(|a| a.ptr)).collect();
            let local = engine::local_ped();
            let real: Vec<usize> = engine::Pool::Peds
                .live()
                .into_iter()
                .filter(|p| *p != local && !skip.contains(p) && super::puppet::human_ped(*p))
                .take(4)
                .collect();
            let count = |v: &[usize]| v.iter().map(|p| unsafe { read_outfit(*p) }.map_or(0, |i| i.len()).to_string()).collect::<Vec<_>>().join(",");
            self.amb_outfit_note = format!("copies[{}] real[{}]", count(&copies), count(&real));
        }
        let driven_cars: Vec<(usize, Vec3)> = self
            .amb_cars
            .values()
            .filter(|(c, e, _)| c.live() && e.flags & revived_proto::ambient_flags::DRIVEN != 0)
            .map(|(c, e, _)| (c.ptr, Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32)))
            .collect();
        let mut seated_now = 0u64;
        let (mut candidates, mut seat_refused) = (0u64, 0u64);
        // Diagnostic: the nearest ped entity to each driven car copy (is the host's driver report there?).
        let near_ped = driven_cars
            .iter()
            .map(|(_, c)| self.amb_peds.values().map(|(_, e, _, _)| Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32).distance(*c)).fold(f32::INFINITY, f32::min))
            .map(|d| if d.is_finite() { format!("{d:.1}") } else { "-".into() })
            .collect::<Vec<_>>()
            .join(",");
        static ACT_ENV: OnceLock<bool> = OnceLock::new();
        let act_on = ACT_ON.load(Relaxed) && *ACT_ENV.get_or_init(|| std::env::var("REVIVED_NPC_ACT").map_or(true, |v| v != "0"));
        let n_force_death = self.native(N_FORCE_PED_DEATH);
        let n_copy_bullet = self.native(N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY);
        let killer_body: Option<usize> = self.actors.values().find(|b| b.live()).map(|b| b.ptr);
        let me_pos = unsafe { engine::position(engine::local_ped()) };
        let me_handle = Handle(unsafe { engine::script_handle(engine::local_ped()) });
        static NO_COLLIDE: OnceLock<bool> = OnceLock::new();
        let n_no_collide = self.native(N_SET_ENTITY_NO_COLLISION_ENTITY).filter(|_| *NO_COLLIDE.get_or_init(|| std::env::var("REVIVED_NPC_NO_COLLIDE").map_or(true, |v| v != "0")));
        let n_scn = self.native(N_TASK_START_SCENARIO_IN_PLACE_HASH);
        let n_clear = self.native(N_CLEAR_PED_TASKS);
        let mut scn_started = std::mem::take(&mut self.amb_ped_scn);
        let mut cower_at = std::mem::take(&mut self.amb_ped_cower);
        cower_at.retain(|k, _| self.amb_peds.contains_key(k));
        let n_cower = self.native(N_TASK_COWER);
        let (n_hands, n_intim) = (self.native(N_TASK_HANDS_UP), self.native(N_TASK_INTIMIDATED));
        let n_face = self.native(N_TASK_TURN_PED_TO_FACE_ENTITY);
        let mut confront_at = std::mem::take(&mut self.amb_confront_at);
        confront_at.retain(|k, _| self.amb_peds.contains_key(k));
        let mut intim_miss = std::mem::take(&mut self.amb_ped_intim_miss);
        intim_miss.retain(|k, _| self.amb_peds.contains_key(k));
        let bodies_here: Vec<usize> = self.actors.values().filter(|b| b.live()).map(|b| b.ptr).collect();
        let test_act = self.test_act.clone();
        // Who a frightened copy is frightened of: the players' bodies here and our own ped.
        let players_here: Vec<usize> = self.actors.values().filter(|b| b.live()).map(|b| b.ptr).chain(std::iter::once(engine::local_ped())).collect();
        scn_started.retain(|k, _| self.amb_peds.contains_key(k));
        let mut kill_sent = std::mem::take(&mut self.amb_ped_kill_sent);
        kill_sent.retain(|k| self.amb_peds.contains_key(k));
        let mut down_sent = std::mem::take(&mut self.amb_ped_down_sent);
        down_sent.retain(|k| self.amb_peds.contains_key(k));
        let mut ko_at = std::mem::take(&mut self.amb_ped_ko);
        ko_at.retain(|k, t| self.amb_peds.contains_key(k) && t.elapsed() < Duration::from_secs(60));
        let (n_writhe, n_ragdoll, n_ko, n_clear_now) = (self.native(N_IS_PED_IN_WRITHE), self.native(N_IS_PED_RAGDOLL), self.native(N_TASK_KNOCKED_OUT), self.native(N_CLEAR_PED_TASKS_IMMEDIATELY));
        let combat = self.amb_combat.clone();
        let aim_handler = grey::AIM_HANDLER.load(Relaxed);
        // A116: where each player is on this screen (our own ped, the others' bodies), for copies to aim at.
        let mut targets: BTreeMap<u8, Vec3> = self.actors.iter().filter(|(_, b)| b.live()).map(|(id, b)| (*id, unsafe { engine::position(b.ptr) })).collect();
        targets.insert(LOCAL_ID.load(Relaxed) as u8, me_pos);
        for t in targets.values_mut() {
            t.z += 0.5;
        }
        targets.remove(&0);
        let fired_lately = self.last_local_shot.is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
        let hurt_test = std::mem::take(&mut self.test_hurt_copy);
        let hurt_key = (hurt_test > 0.0)
            .then(|| {
                self.amb_peds
                    .iter()
                    .filter(|(_, (a, e, _, _))| a.live() && e.flags & revived_proto::ambient_flags::DEAD == 0 && unsafe { engine::ped_vehicle(a.ptr).is_none() })
                    .map(|(k, (a, _, _, _))| (unsafe { engine::position(a.ptr) }.distance(me_pos), *k))
                    .min_by(|x, y| x.0.total_cmp(&y.0))
                    .map(|(_, k)| k)
            })
            .flatten();
        if hurt_key.is_some() {
            self.last_local_shot = Some(Instant::now());
        }
        let fired_lately = fired_lately || hurt_key.is_some();
        let (n_dmg_by, n_dmg_clear) = (self.native(N_HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY), self.native(N_CLEAR_ENTITY_LAST_DAMAGE_ENTITY));
        let local_dmg_ok = unsafe { ped_comp(4, engine::local_ped()) };
        let n_test_bullet = self.native(N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY);
        // After a test bullet the next passes count as "we fired".
        if hurt_test >= 999.0 {
            self.last_local_shot = Some(Instant::now());
        }
        self.amb_copy_health.retain(|k, _| self.amb_peds.contains_key(k));
        for (a, e, _, last_nav) in self.amb_peds.values_mut() {
            let ptr = a.ptr;
            let p = &ptr;
            let at = Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32);
            // A111: a copy follows the host's ped and does not walk around the local player the way the
            // original walks around that player's body on the host; it shoved a standing player along
            // (c93-42). Within 3 m of the local player a copy does not collide with him this frame.
            if unsafe { engine::position(*p) }.distance(me_pos) < 3.0 {
                NO_COLLIDE_NEAR.fetch_add(1, Relaxed);
            }
            if let Some(n) = n_no_collide {
                if unsafe { engine::position(*p) }.distance(me_pos) < 3.0 {
                    unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(*p))).handle(me_handle).bool(true), 0) };
                    NO_COLLIDE_TICKS.fetch_add(1, Relaxed);
                }
            }
            // A119: damage our own shots did to this copy goes to the host as a hit (the damage summed over
            // 200 ms, in steps of 2 points): the original takes it there even though it stands a little off
            // from where we see the copy.
            // SAFETY: a live ped of ours; health is read only with its component present.
            if e.flags & revived_proto::ambient_flags::DEAD == 0 {
                // c93-64: most copies have no health component (the health read found 8 hits of 2 points
                // in 12 shots). The title's own record is asked instead: "has this ped been damaged by
                // that ped" for the local player, cleared after each yes. Each yes counts as 30 points
                // unless the health read saw more.
                let mut took = 0.0f32;
                if hurt_test > 0.0 && hurt_key == Some(e.key) {
                    if hurt_test >= 999.0 {
                        // Test `hurtcopy real`: a real bullet of ours into the copy from 1 m (as our gun's
                        // would be): what follows must find it by itself.
                        if let Some(f) = n_test_bullet {
                            // SAFETY: live peds; the bullet native as for players' shots (A78).
                            unsafe {
                                let at = engine::position(*p);
                                let d = at.distance(me_pos).max(0.5);
                                let from = Vec3::new(at.x + (me_pos.x - at.x) / d, at.y + (me_pos.y - at.y) / d, at.z + 0.35);
                                cmd::invoke(
                                    f,
                                    Args::new().vec3(from).vec3(Vec3::new(at.x, at.y, at.z + 0.3)).i32(25).bool(true).u32(0x7f02_43fe).handle(me_handle).bool(true).f32(-1.0).bool(false).handle(me_handle).handle(Handle::NONE),
                                    0,
                                );
                            }
                        }
                    } else {
                        took = hurt_test;
                    }
                }
                if fired_lately {
                    if let (Some(nh), Some(nc), true) = (n_dmg_by, n_dmg_clear, unsafe { ped_comp(4, *p) } && local_dmg_ok) {
                        // SAFETY: both peds have the component the query reads without a check.
                        unsafe {
                            let hp = Handle(engine::script_handle(*p));
                            if cmd::invoke(nh, Args::new().handle(hp).handle(me_handle).bool(true).bool(false), 1).bool() {
                                cmd::invoke(nc, Args::new().handle(hp), 0);
                                took = took.max(30.0);
                                NPC_HITS_BY_RECORD.fetch_add(1, Relaxed);
                            }
                        }
                    }
                }
                if unsafe { ped_has_health(*p) } {
                    let (h, _) = unsafe { engine::health_and_max(*p) };
                    if let Some(before) = self.amb_copy_health.insert(e.key, h) {
                        if h < before - 0.5 && fired_lately {
                            took = took.max(before - h);
                        }
                    }
                }
                if took > 0.0 {
                    let acc = self.amb_copy_hurt.entry(e.key).or_insert((0.0, Instant::now()));
                    acc.0 += took;
                }
                if self.amb_copy_hurt.get(&e.key).is_some_and(|(_, t)| t.elapsed() >= Duration::from_millis(200)) {
                    if let Some((dmg, _)) = self.amb_copy_hurt.remove(&e.key) {
                        if let Ok(mut q) = super::AMBIENT_KILLS_OUT.lock() {
                            q.push((e.key, 0x80 | (dmg / 2.0).ceil().clamp(1.0, 127.0) as u8));
                        }
                        NPC_HITS_SENT.fetch_add(1, Relaxed);
                    }
                }
            }
            // A110: our copy died here (shot, run over...) while the host's ped lives: tell the host once, so
            // the ped dies there and, through the host's report, on every other screen. A dead copy is left be.
            if unsafe { engine::death_state(*p) } >= g::death_state::DYING {
                if e.flags & revived_proto::ambient_flags::DEAD == 0 && a.high_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)) && kill_sent.insert(e.key) {
                    if let Ok(mut q) = super::AMBIENT_KILLS_OUT.lock() {
                        q.push((e.key, 1));
                    }
                    NPC_KILLS_SENT.fetch_add(1, Relaxed);
                }
                continue;
            }
            // A110: down but alive (knocked out, knocked over, writhing). The host's ped is down: so is the
            // copy. The copy went down here first (a player's punch, a car): the host is told, once.
            if e.flags & revived_proto::ambient_flags::DEAD == 0 && unsafe { engine::ped_vehicle(*p) }.is_none() {
                let hd = Handle(unsafe { engine::script_handle(*p) });
                let ask = |n: Option<usize>| n.is_some_and(|n| unsafe { cmd::invoke(n, Args::new().handle(hd), 1).bool() });
                // c93-53: the writhe query reads a component unchecked; only a ped that has it is asked.
                let n_writhe = n_writhe.filter(|_| unsafe { ped_has_writhe(*p) });
                let down_here = (3..g::death_state::DYING).contains(&unsafe { engine::death_state(*p) }) || ask(n_writhe) || ask(n_ragdoll);
                // What the host is told: the title's own "downed" state or writhing. A copy that only went
                // limp for a moment (bumped by a car copy, put on a spot) is not a reason to knock the
                // original out for 20 s: in c93-48 that happened to a police officer walking up to the host.
                let down_to_report = unsafe { engine::death_state(*p) } == g::death_state::DOWNED || ask(n_writhe);
                let host_down = ped_act(e).flags & act::DOWN != 0;
                let ours = ko_at.get(&e.key).copied();
                if host_down {
                    if !down_here && ours.is_none_or(|t| t.elapsed() >= Duration::from_secs(4)) && unsafe { ped_has_tasks(*p) } {
                        if let Some(n) = n_ko {
                            unsafe { cmd::invoke(n, Args::new().handle(hd).i32(KO_MS).bool(false), 0) };
                            ko_at.insert(e.key, Instant::now());
                            NPC_KOS_COPIED.fetch_add(1, Relaxed);
                        }
                    }
                    if unsafe { engine::position(*p) }.distance(at) > 4.0 {
                        unsafe { engine::set_entity_position(*p, at, true) };
                    }
                    continue;
                }
                if down_here {
                    match ours {
                        // We put it down for the host and the host's ped is up again: get it up.
                        Some(t) if t.elapsed() >= Duration::from_millis(1500) => {
                            unsafe {
                                // A downed ped is got up the title's way (viper's heal: health back, downed
                                // bits cleared); then its tasks are dropped so it stands.
                                if engine::death_state(*p) == g::death_state::DOWNED && ped_has_health(*p) {
                                    engine::heal(*p);
                                }
                                if let Some(n) = n_clear_now {
                                    cmd::invoke(n, Args::new().handle(hd).bool(false).bool(false), 0);
                                }
                            }
                            ko_at.insert(e.key, Instant::now() - Duration::from_secs(4));
                        }
                        Some(_) => {}
                        // It went down here: tell the host (once per copy).
                        None => {
                            if down_to_report && a.high_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)) && down_sent.insert(e.key) {
                                if let Ok(mut q) = super::AMBIENT_KILLS_OUT.lock() {
                                    q.push((e.key, 2));
                                }
                                NPC_DOWNS_SENT.fetch_add(1, Relaxed);
                            }
                        }
                    }
                    continue;
                }
            }
            // A driver: the host reported it at its car's spot. Keep it in the driven copy there.
            if let Some((car, _)) = driven_cars.iter().filter(|(_, c)| c.distance(at) < 3.0).min_by(|x, y| x.1.distance(at).total_cmp(&y.1.distance(at))) {
                candidates += 1;
                unsafe {
                    if engine::ped_vehicle(*p) != Some(*car) {
                        if !engine::seat_ped(*p, *car, 0) {
                            seat_refused += 1;
                        }
                    } else {
                        seated_now += 1;
                    }
                }
                continue;
            }
            unsafe {
                if e.flags & revived_proto::ambient_flags::DEAD != 0 {
                    // Once a second until it takes (dying shows a frame or two after the call).
                    if last_nav.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                        *last_nav = Some(Instant::now());
                        // A123 (c93-71 m26, c93-74 m5-6: a guard the host had killed stood on the
                        // follower): a copy without the health component cannot be set to 0 and stayed alive
                        // for good. It gets what the host's originals get (c93-64): a deadly bullet from
                        // half a metre, once a second until it is dying, owned by another player's body
                        // (never by our own player: that would be our murder).
                        // c93-95/96-dry: a copy we knocked out (its original lay wounded for half a
                        // second before it died) is in death state 4, and neither `_FORCE_PED_DEATH` (161
                        // tries) nor bullets (17) nor health 0 (c93-38) finish a knocked-out ped: it lay
                        // "knocked out" and would have got up. It is got up the title's way first (health
                        // back, tasks dropped) and killed in the same step.
                        if engine::death_state(*p) == g::death_state::DOWNED && ped_has_health(*p) {
                            engine::heal(*p);
                            if let Some(n) = n_clear_now {
                                cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(*p))).bool(false).bool(false), 0);
                            }
                            set_health(*p, 0.0);
                            DOWNED_SHOTS.fetch_add(1, Relaxed);
                        }
                        if !kill_npc(*p, n_force_death) && engine::death_state(*p) < g::death_state::DYING && !ped_has_health(*p) {
                            if let Some(f) = n_copy_bullet {
                                let owner = killer_body.map_or(Handle::NONE, |b| Handle(engine::script_handle(b)));
                                deadly_bullet(f, *p, owner, COPY_DEATH_SHOTS.load(Relaxed) as u32);
                                COPY_DEATH_SHOTS.fetch_add(1, Relaxed);
                            }
                        }
                    }
                    continue;
                }
                // The host's ped is on foot now (it got out, or the host reuses the key for a walker) but our
                // copy still sits in a car copy: out it comes (c93-38: one such copy was "put on the spot" 162
                // times while it sat in a car 46 m away; a seated ped does not move).
                if let Some(veh) = engine::ped_vehicle(*p) {
                    if last_nav.is_none_or(|t| t.elapsed() >= Duration::from_millis(1000)) {
                        *last_nav = Some(Instant::now());
                        leave_vehicle(*p, veh, true);
                        PED_UNSEATED.fetch_add(1, Relaxed);
                    }
                    continue;
                }
                let cur = engine::position(*p);
                let err = cur.distance(at);
                let speed = (e.vel[0] * e.vel[0] + e.vel[1] * e.vel[1]).sqrt();
                let act = ped_act(e);
                let key = e.key;
                let hd = Handle(engine::script_handle(*p));
                // A109: the host's ped uses a scenario (leaning, sitting, on the phone at a spot...): the copy
                // is put on its spot and given the same scenario type, in place, once; the title plays it.
                // A123 (c93-106-dry): a clerk at his counter is in a scenario and intimidated at once. His copy
                // was given the scenario here and never got as far as the reaction below (20 tries, none
                // held: the scenario was started again over each one). Frightened comes first.
                let react = (act.flags | test_act.get(&key).copied().unwrap_or(0)) & (act::COWER | act::SURRENDER);
                if react == 0 && act_on && act.scenario != 0 && at.distance(me_pos) >= 1.5 {
                    if scn_started.get(&key) != Some(&act.scenario) {
                        if let (Some(n), true) = (n_scn, ped_has_tasks(*p)) {
                            engine::set_entity_position(*p, at, true);
                            engine::set_entity_heading(*p, ped_yaw(e));
                            cmd::invoke(n, Args::new().handle(hd).u32(act.scenario).i32(-1).bool(true).u32(0).f32(-1.0).bool(false), 0);
                            scn_started.insert(key, act.scenario);
                            ACT_SCENARIOS.fetch_add(1, Relaxed);
                        }
                    } else if err > 3.0 {
                        engine::set_entity_position(*p, at, true);
                    }
                    continue;
                }
                if scn_started.remove(&key).is_some() {
                    if let Some(n) = n_clear {
                        cmd::invoke(n, Args::new().handle(hd).bool(false).bool(false), 0);
                    }
                }
                // A135 (tester 2026-12-09: "when warnings are given by the guard or employees its not synced"): the
                // host's ped tells a player off; the copy turns to face the nearest player for 2 s, again every 2 s
                // while it lasts.
                if react == 0 && act.flags & act::CONFRONT != 0 && confront_at.get(&key).is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                    if let (Some(n), true) = (n_face, ped_has_tasks(*p)) {
                        let target = std::iter::once(engine::local_ped())
                            .chain(bodies_here.iter().copied())
                            .map(|b| (engine::position(b).distance(cur), b))
                            .min_by(|a, b| a.0.total_cmp(&b.0))
                            .map(|(_, b)| b);
                        if let Some(t) = target {
                            cmd::invoke(n, Args::new().handle(hd).handle(Handle(engine::script_handle(t))).i32(2000), 0);
                            confront_at.insert(key, Instant::now());
                            NPC_CONFRONTS.fetch_add(1, Relaxed);
                        }
                    }
                }
                // A123 (the tester, c93-102-play: "NPC cower animations aren't tracked"): the host's ped
                // cowers, so does the copy, where the original is: the title's cower task for 4 s, given
                // again every 3 s while the original still cowers, dropped when it stops.
                if react != 0 {
                    // Intimidated: the title's own task towards the nearest player, so the copy does what its
                    // kind does (a guard kneels, a clerk crouches). The task stays until it is cleared, so it
                    // is given once and again only if the copy has lost it; cower and hands-up run 4 s and
                    // are given again every 3 s.
                    // c93-106-dry (the tester played game 1): two of three copies took the intimidated task
                    // (the guard and one clerk: 366 and 367 in their lists, `_IS_PED_INTIMIDATED` yes); the
                    // third never did in 20 tries (the tester: "guard is cowering now but normal npcs are
                    // not"). A copy that does not have the task 2 s after it was given gets it once more
                    // towards a player's body, and after two misses the cower task instead.
                    let misses = intim_miss.get(&key).copied().unwrap_or(0);
                    let mode = if SURRENDER_MODE.load(Relaxed) == 0 && misses >= 2 { 2 } else { SURRENDER_MODE.load(Relaxed) };
                    let intim = react & act::SURRENDER != 0 && mode == 0;
                    let has_intim = ped_task_list(*p).iter().any(|t| t.0 == TASK_TYPE_INTIMIDATED);
                    let due = if intim {
                        cower_at.get(&key).is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) && !has_intim
                    } else {
                        cower_at.get(&key).is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
                    };
                    if due && ped_has_tasks(*p) {
                        if intim && cower_at.contains_key(&key) {
                            intim_miss.insert(key, misses + 1);
                            INTIM_MISSES.fetch_add(1, Relaxed);
                        }
                        let alive = |b: &usize| engine::death_state(*b) < g::death_state::DYING;
                        let nearest = |l: &[usize]| l.iter().copied().filter(alive).min_by(|x, y| engine::position(*x).distance(cur).total_cmp(&engine::position(*y).distance(cur)));
                        let from = if misses == 0 { nearest(&players_here) } else { nearest(&bodies_here).or_else(|| nearest(&players_here)) };
                        let from_h = from.map_or(Handle::NONE, |b| Handle(engine::script_handle(b)));
                        let given = if react & act::SURRENDER != 0 && mode != 2 {
                            match (mode, n_intim, n_hands, from) {
                                (0, Some(n), _, Some(_)) => {
                                    cmd::invoke(n, Args::new().handle(hd).handle(from_h).i32(0).bool(false).bool(false).bool(false).bool(false).bool(false), 1);
                                    true
                                }
                                (_, _, Some(n), _) => {
                                    cmd::invoke(n, Args::new().handle(hd).i32(4000).handle(from_h).i32(-1).i32(0), 0);
                                    true
                                }
                                _ => false,
                            }
                        } else {
                            false
                        };
                        if given {
                            NPC_SURRENDERS.fetch_add(1, Relaxed);
                        } else if let Some(n) = n_cower {
                            cmd::invoke(n, Args::new().handle(hd).i32(4000).handle(Handle::NONE).i32(0), 0);
                            NPC_COWERS.fetch_add(1, Relaxed);
                        }
                        cower_at.insert(key, Instant::now());
                    }
                    if err > 1.5 && at.distance(me_pos) >= 1.2 {
                        engine::set_entity_position(*p, at, true);
                    }
                    continue;
                }
                intim_miss.remove(&key);
                if cower_at.remove(&key).is_some() {
                    if let Some(n) = n_clear {
                        cmd::invoke(n, Args::new().handle(hd).bool(false).bool(false), 0);
                    }
                }
                // Too far to walk it off without it showing: put on the spot (was 8 m: copies trailed for
                // seconds behind a group that had turned a corner).
                if err > 3.5 {
                    if at.distance(me_pos) < 1.2 {
                        continue; // not onto the local player
                    }
                    engine::set_entity_position(*p, at, true);
                    engine::set_entity_heading(*p, ped_yaw(e));
                    PED_WARPS.fetch_add(1, Relaxed);
                    if let Ok(mut w) = PED_WARP_LOG.lock() {
                        let r = w.entry(key).or_insert((0, 0.0, 0.0, 0.0));
                        *r = (r.0 + 1, err, at.z - cur.z, speed);
                    }
                    continue;
                }
                // A116: the host's ped has a gun out. The copy holds the same one; while the original has a
                // target the copy keeps its gun on that target (the player's own ped or body here) with the
                // title's go-to-while-aiming task, standing or moving as the original does.
                if let Some((weapon, target, cflags, _)) = combat.get(&key).copied() {
                    arm(a, weapon);
                    if cflags & revived_proto::combat_flags::AIMING != 0 && aim_handler != 0 && a.weapon_shown != 0 {
                        let aim = targets.get(&target).copied().unwrap_or_else(|| {
                            let h = ped_yaw(e);
                            Vec3::new(at.x - h.sin() * 20.0, at.y + h.cos() * 20.0, at.z + 0.5)
                        });
                        let standing = speed < 0.3;
                        let d = Vec3::new(aim.x - at.x, aim.y - at.y, 0.0);
                        let len = (d.x * d.x + d.y * d.y).sqrt().max(0.1);
                        // A standing copy gets a goal 4 m towards its target and a move ratio of 0: it never
                        // arrives, so the gun stays up (c93-27, as for players' bodies).
                        let goal = if standing { Vec3::new(cur.x + d.x / len * 4.0, cur.y + d.y / len * 4.0, cur.z) } else { at };
                        let moved = a.aim_at.is_none_or(|(x, g)| x.distance(aim) > 1.5 || g.distance(goal) > 1.0);
                        let due = last_nav.is_none_or(|t| t.elapsed() >= Duration::from_millis(3000));
                        let settle = last_nav.is_none_or(|t| t.elapsed() >= Duration::from_millis(400));
                        if due || (moved && settle) {
                            a.aim_at = Some((aim, goal));
                            *last_nav = Some(Instant::now());
                            Self::grey_aim_task(aim_handler, hd, goal, aim, if standing { 0.0 } else { mbr_for_speed(speed).max(1.0) });
                            NPC_AIM_TASKS.fetch_add(1, Relaxed);
                        }
                        continue;
                    }
                } else if a.weapon_shown != 0 {
                    arm(a, 0);
                    a.aim_at = None;
                }
                if speed < 0.25 {
                    // The host's ped stands: stand on its spot facing its way (people talking face each
                    // other; a copy that only stopped walking faced wherever its path left it).
                    if err > 0.6 && last_nav.is_none_or(|t| t.elapsed() >= Duration::from_millis(300)) {
                        *last_nav = Some(Instant::now());
                        cmd::call(&g::TASK_NAV_TO_COORD, Args::new().handle(hd).vec3(at).f32(1.0), 0);
                    } else if err <= 0.6 {
                        let dh = (engine::heading(*p) - ped_yaw(e)).rem_euclid(std::f32::consts::TAU);
                        if dh.min(std::f32::consts::TAU - dh) > 0.35 {
                            engine::set_entity_heading(*p, ped_yaw(e));
                        }
                    }
                    continue;
                }
                // Walking: head for where the host's ped will be in 0.6 s, at its gait, one notch faster
                // when behind by more than 1.2 m (catch up instead of trailing), refreshed 4 times a second.
                let lead = 0.6;
                let goal = Vec3::new(at.x + (e.vel[0] * lead).clamp(-4.0, 4.0), at.y + (e.vel[1] * lead).clamp(-4.0, 4.0), at.z);
                if last_nav.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
                    *last_nav = Some(Instant::now());
                    // The host ped's own move blend ratio when the title gave one; else from its speed, by what
                    // the host's walkers measured in c93-37 (0.21 → 0.8 m/s, 0.59 → 1.2, 0.79 → 1.4, 0.89 →
                    // 1.6, 2.0 → over 2 m/s). Every walker used to get 1.0, about 1.7 m/s: faster than nearly
                    // all of them, so a copy overshot, stopped and started again.
                    let base = if act.mbr > 0.0 { act.mbr } else { mbr_for_speed(speed) };
                    let gait = if err > 1.2 { (base + 0.3).min(3.0) } else { base };
                    cmd::call(&g::TASK_NAV_TO_COORD, Args::new().handle(hd).vec3(goal).f32(gait), 0);
                }
            }
        }
        self.amb_ped_scn = scn_started;
        self.amb_ped_kill_sent = kill_sent;
        self.amb_ped_down_sent = down_sent;
        self.amb_ped_ko = ko_at;
        self.amb_ped_cower = cower_at;
        self.amb_ped_intim_miss = intim_miss;
        self.amb_confront_at = confront_at;
        self.amb_drivers = seated_now;
        self.amb_driver_note = format!("driven_copies={} candidates={candidates} seat_refused={seat_refused} nearest_ped=[{near_ped}]", driven_cars.len());
    }

    /// A111: the local player goes for a seat another player's body sits in (the game would pull the body
    /// out, we put it back every tick, and both get thrown about): the attempt is stopped, and the player
    /// is sent to the front passenger seat when that one is free.
    fn car_guard(&mut self, local: usize) {
        if self.cars.is_empty() {
            return;
        }
        let me = Handle(unsafe { engine::script_handle(local) });
        let (Some(n_entering), Some(n_seat_try), Some(n_seat_of), Some(n_clear)) = (
            self.native(N_GET_VEHICLE_PED_IS_ENTERING),
            self.native(N_GET_SEAT_PED_IS_TRYING_TO_ENTER),
            self.native(N_GET_SEAT_PED_IS_USING),
            self.native(N_CLEAR_PED_TASKS),
        ) else {
            return;
        };
        let target = unsafe { cmd::invoke(n_entering, Args::new().handle(me).bool(false), 2).handle() };
        if target.is_none() {
            return;
        }
        let Some((id, car)) = self.cars.iter().find(|(_, c)| c.live() && unsafe { engine::script_handle(c.ptr) }[0] == target.0[0]).map(|(id, c)| (*id, c.ptr)) else {
            return;
        };
        let Some(body) = self.actors.get(&id).map(|a| a.ptr) else { return };
        if unsafe { engine::ped_vehicle(body) } != Some(car) {
            return;
        }
        unsafe {
            let want = cmd::invoke(n_seat_try, Args::new().handle(me), 1).i32();
            let theirs = cmd::invoke(n_seat_of, Args::new().handle(Handle(engine::script_handle(body))), 1).i32();
            if want != theirs {
                return;
            }
            cmd::invoke(n_clear, Args::new().handle(me).bool(false).bool(false), 0);
            JACKS_BLOCKED.fetch_add(1, Relaxed);
            if let (Some(n_free), Some(n_enter)) = (self.native(N_IS_VEHICLE_SEAT_FREE), self.native(N_TASK_ENTER_VEHICLE)) {
                let h = Handle(engine::script_handle(car));
                // The first free seat that is not theirs (front passenger first).
                if let Some(seat) = [0, 1, 2, -1].into_iter().filter(|s| *s != theirs).find(|s| cmd::invoke(n_free, Args::new().handle(h).i32(*s), 1).bool()) {
                    cmd::invoke(n_enter, Args::new().handle(me).handle(h).i32(-1).i32(seat).f32(1.0).i32(1), 0);
                }
            }
        }
    }

    /// A114: vehicle parts. Four times a second: (1) the car the local player sits in is read (doors fully
    /// open, doors broken off, tyres burst, windows gone) and sent when it changed, and every 15 s while not
    /// all zero; (2) as world host, the ambient vehicles of the last report are read, 12 per pass, the same
    /// way; (3) states received are applied to that player's car copy or to our copy of the host's vehicle,
    /// part by part, only where they differ from what we last applied. `REVIVED_VEH_STATUS=0` turns it off.
    fn veh_status_tick(&mut self, local: usize) {
        static ON: OnceLock<bool> = OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("REVIVED_VEH_STATUS").map_or(true, |v| v != "0")) {
            return;
        }
        if self.veh_status_at.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
            return;
        }
        self.veh_status_at = Some(Instant::now());
        let Some(n) = VehNatives::get(self) else { return };
        // (1) and (2): what to read.
        let mut read: Vec<(u16, usize)> = Vec::new();
        let mine = unsafe { engine::ped_vehicle(local) };
        if let Some(car) = mine {
            self.veh_last_mine = engine::Pool::Vehicles.slot_of(car).map(|s| (car, s));
        }
        // Out of it: the car we left, while it is still that car and we are near it (trunk, doors, a shot-out tyre).
        let left = self.veh_last_mine.filter(|(c, s)| {
            mine.is_none() && engine::Pool::Vehicles.slot_of(*c) == Some(*s) && unsafe { engine::position(*c).distance(engine::position(local)) } <= 30.0
        });
        let status0 = mine.or(left.map(|(c, _)| c));
        if status0 != self.veh_status0_car {
            // Another car (or none): its state starts from "nothing sent".
            self.veh_status_sent.remove(&0);
            self.veh_status0_car = status0;
        }
        if let Some(car) = status0 {
            read.push((0, car));
            if mine.is_none() {
                VEH_STATUS_LEFT_READ.fetch_add(1, Relaxed);
            }
        }
        if AMBIENT_HOST.load(Relaxed) & 0x100 != 0 {
            let keys: Vec<u16> = self.amb_last_keys.iter().filter(|(kind, _)| *kind == revived_proto::AmbientKind::Vehicle as u8).map(|(_, k)| *k).collect();
            if !keys.is_empty() {
                let by_key: BTreeMap<u16, usize> = engine::Pool::Vehicles.live().into_iter().map(|c| ((unsafe { engine::entity_id(c) } & 0xffff) as u16, c)).collect();
                for i in 0..12.min(keys.len()) {
                    let k = keys[(self.veh_status_cursor + i) % keys.len()];
                    if let (true, Some(c)) = (k != 0, by_key.get(&k)) {
                        read.push((k, *c));
                    }
                }
                self.veh_status_cursor = (self.veh_status_cursor + 12) % keys.len();
            }
        }
        // A114: the parts fitted to each of them, sent when the list changed (the car we sit in also every 20 s,
        // for players who joined since); at most 3 lists per pass.
        let mut looks = 0;
        for (key, car) in &read {
            let items = veh_items(*car);
            if items.is_empty() || looks >= 3 {
                continue;
            }
            let fold = look_fold(&items);
            let due = match self.veh_look_sent.get(key) {
                Some((f, t)) => *f != fold || (*key == 0 && t.elapsed() >= Duration::from_secs(20)),
                None => true,
            };
            if due {
                if let Ok(mut q) = super::VEHICLE_LOOK_OUT.lock() {
                    if q.len() < 48 {
                        q.push((*key, items));
                        self.veh_look_sent.insert(*key, (fold, Instant::now()));
                        VEH_LOOKS_SENT.fetch_add(1, Relaxed);
                        looks += 1;
                    }
                }
            }
        }
        for (key, car) in read {
            let bits = unsafe { n.read(car) };
            let last = self.veh_status_sent.get(&key).copied();
            // Health wobbles by a point or two: a change of less than 8 (of 250) alone is not sent.
            let differs = |a: [u8; 6], b: [u8; 6]| a[..4] != b[..4] || a[4].abs_diff(b[4]) >= 8 || a[5].abs_diff(b[5]) >= 8;
            let changed = last.map_or(differs(bits, VEH_PRISTINE), |(b, _)| differs(b, bits));
            let resend = differs(bits, VEH_PRISTINE) && last.is_some_and(|(_, t)| t.elapsed() >= Duration::from_secs(15));
            if changed || resend {
                self.veh_status_sent.insert(key, (bits, Instant::now()));
                if let Ok(mut q) = super::VEHICLE_STATUS_OUT.lock() {
                    if q.len() < 64 {
                        q.push((key, bits));
                        VEH_STATUS_SENT.fetch_add(1, Relaxed);
                    }
                }
            }
        }

        // (3) apply.
        let incoming: Vec<(u8, u16, [u8; 6])> = super::VEHICLE_STATUS_IN.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        for (id, key, bits) in incoming {
            self.veh_status_want.insert((id, key), bits);
        }
        let live: Vec<usize> = engine::Pool::Vehicles.live();
        self.veh_status_have.retain(|c, _| live.contains(c));
        let wants: Vec<((u8, u16), [u8; 6])> = self.veh_status_want.iter().map(|(k, v)| (*k, *v)).collect();
        for ((id, key), bits) in wants {
            let car = if id != 0 {
                self.cars.get(&id).filter(|c| c.live() && c.settled.is_some()).map(|c| c.ptr).or_else(|| {
                    // They are out of it: the copy they left, still parked here.
                    let p = *self.parked_of.get(&id)?;
                    self.parked.iter().find(|c| c.ptr == p && c.live()).map(|c| c.ptr)
                })
            } else {
                self.amb_cars.get(&key).or_else(|| self.amb_parked.get(&key)).filter(|(c, _, _)| c.live() && (c.settled.is_some() || c.adopted)).map(|(c, _, _)| c.ptr)
            };
            let Some(car) = car else { continue };
            let have = self.veh_status_have.get(&car).copied().unwrap_or(VEH_PRISTINE);
            if have != bits {
                unsafe { n.apply(car, have, bits) };
                self.veh_status_have.insert(car, bits);
                VEH_STATUS_APPLIED.fetch_add(1, Relaxed);
            }
        }
        // Wants for vehicles that are gone do not pile up.
        if self.veh_status_want.len() > 300 {
            let (cars, amb, parked) = (&self.cars, &self.amb_cars, &self.amb_parked);
            self.veh_status_want.retain(|(id, key), _| if *id != 0 { cars.contains_key(id) } else { amb.contains_key(key) || parked.contains_key(key) });
        }
    }

    /// A116: our own wanted level goes to the others when it changes and every 10 s while above 0; theirs
    /// are kept for 25 s after they were last heard.
    fn wanted_tick(&mut self, local: usize) {
        if let Ok(mut q) = super::WANTED_IN.lock() {
            for (id, level) in q.drain(..) {
                self.wanted.insert(id, (level, Instant::now()));
            }
        }
        self.wanted.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(25));
        if self.wanted_at.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.wanted_at = Some(Instant::now());
        // A116: a player who only stands near a wanted host got a wanted level of its own from the title as
        // soon as armed police copies were around it (c93-51, -54, -55: 2-3 stars before any shot; the server
        // then made it the host and its officers arrested it). While the host we follow is wanted, the title's
        // maximum wanted level is 0 here; it goes back to what it was when that ends.
        // `REVIVED_WANTED_CAP=0` turns this off.
        {
            static ON: OnceLock<bool> = OnceLock::new();
            let h = AMBIENT_HOST.load(Relaxed);
            let host = (h & 0xff) as u8;
            let cap = *ON.get_or_init(|| std::env::var("REVIVED_WANTED_CAP").map_or(true, |v| v != "0"))
                && host != 0
                && h & 0x100 == 0
                && self.wanted.get(&host).is_some_and(|(l, _)| *l > 0);
            if cap != self.wanted_capped.is_some() {
                if let (Some(get), Some(set)) = (self.native(N_GET_MAX_WANTED_LEVEL), self.native(N_SET_MAX_WANTED_LEVEL)) {
                    // SAFETY: two commands without entity arguments (fn 0x3E86760, fn 0x3E90B70).
                    unsafe {
                        match self.wanted_capped.take() {
                            Some(before) => {
                                cmd::invoke(set, Args::new().i32(before), 0);
                            }
                            None => {
                                let before = cmd::invoke(get, &Args::new(), 1).i32().clamp(0, 6);
                                cmd::invoke(set, Args::new().i32(0), 0);
                                self.wanted_capped = Some(if before == 0 { 5 } else { before });
                                WANTED_CAPS.fetch_add(1, Relaxed);
                            }
                        }
                    }
                }
            }
        }
        let Some(n) = self.native(N_GET_PLAYER_WANTED_LEVEL) else { return };
        // SAFETY: the local player's ped; the native resolves the handle itself (fn 0x3E885A0).
        let level = unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(local))), 1).i32() }.clamp(0, 6) as u8;
        LOCAL_WANTED.store(level as u32, Relaxed);
        let due = match self.wanted_sent {
            Some((l, t)) => l != level || (level > 0 && t.elapsed() >= Duration::from_secs(10)),
            None => level > 0,
        };
        let again = level == 0 && self.wanted_zero_again.is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
        if due || again {
            self.wanted_zero_again = (due && level == 0).then(Instant::now);
            self.wanted_sent = Some((level, Instant::now()));
            if let Ok(mut w) = super::WANTED_OUT.lock() {
                *w = Some(level);
            }
        }
    }

    /// A116 (a host of an area only): what our NPCs do with guns, for the players who follow us. Four times
    /// a second every NPC on foot within 100 m of a player is looked at: the weapon in its hand, the player
    /// it has as its target, whether it is in or going into cover, whether it is police. An armed one is
    /// then watched every tick for shots. Changes go out at once, the rest every 3 s while it is armed.
    /// Police near a wanted player who follows us are sent after that player's body (the title's combat
    /// task), up to 4 every 2 s: on this game that player is a ped we made, the title's wanted system does
    /// not know it. `REVIVED_NPC_COMBAT=0` turns all of it off.
    fn npc_combat_host(&mut self, local: usize) {
        static ON: OnceLock<bool> = OnceLock::new();
        let hosting = AMBIENT_HOST.load(Relaxed) & 0x100 != 0;
        if !hosting || !ambient_peds_on() || !*ON.get_or_init(|| std::env::var("REVIVED_NPC_COMBAT").map_or(true, |v| v != "0")) {
            self.npc_combat.clear();
            self.law_peds.clear();
            return;
        }
        let (Some(n_target), Some(n_shooting)) = (self.native(N_GET_CURRENT_TARGET_FOR_PED), self.native(N_IS_PED_SHOOTING)) else { return };
        let (n_cover_aim, n_cover_go, n_group) =
            (self.native(N_IS_PED_AIMING_FROM_COVER), self.native(N_IS_PED_GOING_INTO_COVER), self.native(N_GET_PED_RELATIONSHIP_GROUP_HASH));
        let my_id = LOCAL_ID.load(Relaxed) as u8;
        let bodies: Vec<(u8, usize)> = self.actors.iter().filter(|(_, a)| a.live()).map(|(id, a)| (*id, a.ptr)).collect();
        if self.npc_combat_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
            self.npc_combat_at = Some(Instant::now());
            // SAFETY: live pool peds with the components the natives read (checked per ped).
            unsafe {
                let me = engine::position(local);
                let centres: Vec<Vec3> = std::iter::once(me).chain(bodies.iter().map(|(_, b)| engine::position(*b))).collect();
                let ours: Vec<usize> = bodies.iter().map(|(_, b)| *b).chain(self.amb_peds.values().map(|(a, _, _, _)| a.ptr)).chain(std::iter::once(local)).collect();
                let mut seen: BTreeSet<u16> = BTreeSet::new();
                self.law_peds.clear();
                for ped in engine::Pool::Peds.live() {
                    if ours.contains(&ped) || !super::puppet::human_ped(ped) {
                        continue;
                    }
                    let at = engine::position(ped);
                    if !centres.iter().any(|c| c.distance(at) <= 100.0) || engine::death_state(ped) != 0 || !ped_has_tasks(ped) {
                        continue;
                    }
                    let hd = Handle(engine::script_handle(ped));
                    // Police: the "COP" relationship group (c93-47: 4 peds with it arrived 70 s after the host
                    // got a wanted level; none before). In their car or on foot.
                    let law = n_group.is_some_and(|n| cmd::invoke(n, Args::new().handle(hd), 1).u32() == REL_GROUP_COP);
                    // c93-49: 10 police peds within 60 m were all skipped here because they have no health
                    // component (peds sitting in vehicles don't); only the on-foot work below needs it.
                    if law {
                        self.law_peds.push(ped);
                    }
                    if engine::ped_vehicle(ped).is_some() {
                        continue;
                    }
                    // c93-50: the 10 officers on foot around the host had no health component either (the
                    // check that marks far, simplified peds), so it is not asked for here. What is called on
                    // them was read for null handling: the target native uses the task component (checked
                    // above), the shooting native checks its component; the cover natives are only called on
                    // peds with the health component.
                    let full = ped_has_health(ped);
                    let weapon = held_item(ped);
                    let armed = weapon != 0 && weapon != UNARMED && engine::weapon_exists(weapon);
                    let key = (engine::entity_id(ped) & 0xffff) as u16;
                    if !armed {
                        continue;
                    }
                    seen.insert(key);
                    let t = cmd::invoke(n_target, Args::new().handle(hd), 2).handle();
                    let target_ptr = if t.is_none() { 0 } else { cmd::entity_from_handle(t) };
                    let target = if target_ptr == 0 {
                        0
                    } else if target_ptr == local {
                        my_id
                    } else {
                        bodies.iter().find(|(_, b)| *b == target_ptr).map_or(0, |(id, _)| *id)
                    };
                    let cover = full && [n_cover_aim, n_cover_go].into_iter().flatten().any(|n| cmd::invoke(n, Args::new().handle(hd), 1).i32() != 0);
                    use revived_proto::combat_flags as cf;
                    let flags = if target_ptr != 0 { cf::COMBAT | cf::AIMING } else { 0 } | if cover { cf::COVER } else { 0 } | if law { cf::LAW } else { 0 };
                    let c = self.npc_combat.entry(key).or_insert(NpcCombat { ped, weapon, target, flags, shots: 0, shot_at: None, sent: None, ammo: None });
                    (c.ped, c.weapon, c.target, c.flags) = (ped, weapon, target, flags);
                }
                // No longer armed, dead or gone: the followers hear "no weapon" now and once more in a second.
                let again: Vec<u16> = self.combat_gone.iter().filter(|(k, t)| t.elapsed() >= Duration::from_secs(1) && !seen.contains(k)).map(|(k, _)| *k).collect();
                self.combat_gone.retain(|(_, t)| t.elapsed() < Duration::from_secs(1));
                let gone: Vec<u16> = self.npc_combat.keys().filter(|k| !seen.contains(k)).copied().collect();
                self.combat_gone.extend(gone.iter().map(|k| (*k, Instant::now())));
                for key in gone.into_iter().chain(again) {
                    self.npc_combat.remove(&key);
                    if let Ok(mut q) = super::AMBIENT_COMBAT_OUT.lock() {
                        if q.len() < 64 {
                            q.push((key, 0, 0, 0, 0));
                        }
                    }
                }
            }
        }
        // Every tick: shots of the armed ones, and what is due to go out.
        for (key, c) in self.npc_combat.iter_mut() {
            if engine::Pool::Peds.slot_of(c.ped).is_none() {
                continue;
            }
            // SAFETY: a live ped that had its task component a moment ago.
            let shooting = unsafe { cmd::invoke(n_shooting, Args::new().handle(Handle(engine::script_handle(c.ped))), 1).bool() };
            if shooting && c.shot_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(90)) {
                c.shot_at = Some(Instant::now());
                c.shots = c.shots.wrapping_add(1);
                NPC_SHOTS_SEEN.fetch_add(1, Relaxed);
            }
            // c93-55: the title's "is shooting" flag is up for one frame and this query never saw it, not
            // even for the local player's own real shots (0 ticks for 6 shots). So, as for players (A78):
            // a drop in the rounds the ped has for its weapon is shots fired.
            // SAFETY: a live ped; the ammo command null-checks what it reads.
            let ammo = unsafe { ammo_of(c.ped, c.weapon) };
            if let (Some(now), Some(before)) = (ammo, c.ammo) {
                if now < before && before - now <= 8 && !shooting {
                    c.shots = c.shots.wrapping_add((before - now) as u8);
                    NPC_SHOTS_SEEN.fetch_add((before - now) as u64, Relaxed);
                    NPC_SHOTS_BY_AMMO.fetch_add((before - now) as u64, Relaxed);
                }
            }
            c.ammo = ammo;
            let now = (c.weapon, c.target, c.flags, c.shots);
            let due = match c.sent {
                Some((s, t)) => (s != now && t.elapsed() >= Duration::from_millis(120)) || t.elapsed() >= Duration::from_secs(3),
                None => true,
            };
            if due {
                if let Ok(mut q) = super::AMBIENT_COMBAT_OUT.lock() {
                    if q.len() < 64 {
                        q.push((*key, c.weapon, c.target, c.flags, c.shots));
                        c.sent = Some((now, Instant::now()));
                        NPC_COMBAT_SENT.fetch_add(1, Relaxed);
                    }
                }
            }
        }
        // Police and a wanted player who follows us.
        if self.law_sent_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) && !self.law_peds.is_empty() {
            self.law_sent_at = Some(Instant::now());
            let Some(n_combat) = self.native(N_TASK_COMBAT_PED) else { return };
            self.law_tasked.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(60));
            for (id, body) in &bodies {
                if self.wanted.get(id).is_none_or(|(l, _)| *l == 0) {
                    continue;
                }
                // SAFETY: live peds; the natives as the title declares them.
                unsafe {
                    let at = engine::position(*body);
                    let hb = Handle(engine::script_handle(*body));
                    let mut sent = 0;
                    for cop in self.law_peds.iter().copied().filter(|c| engine::Pool::Peds.slot_of(*c).is_some()) {
                        if sent >= 4 {
                            break;
                        }
                        if engine::position(cop).distance(at) > 80.0 || !ped_has_tasks(cop) {
                            continue;
                        }
                        let hc = Handle(engine::script_handle(cop));
                        let t = cmd::invoke(n_target, Args::new().handle(hc), 2).handle();
                        if !t.is_none() && cmd::entity_from_handle(t) == *body {
                            continue;
                        }
                        // Once per officer and player in 20 s: asked again every 2 s (c93-47: 8 times in 15 s
                        // for one officer) the task starts over each time and never gets anywhere.
                        let cop_id = engine::entity_id(cop);
                        if self.law_tasked.get(&cop_id).is_some_and(|(p, t)| p == id && t.elapsed() < Duration::from_secs(20)) {
                            continue;
                        }
                        self.law_tasked.insert(cop_id, (*id, Instant::now()));
                        cmd::invoke(n_combat, Args::new().handle(hc).handle(hb).u32(0).i32(16).i32(0).i32(0), 0);
                        LAW_SENT.fetch_add(1, Relaxed);
                        sent += 1;
                    }
                }
            }
        }
    }

    /// A116 (a follower): what the host said about its armed peds is kept by key, and the shots it counted
    /// are played here: a bullet from our copy towards the copy's target, with damage only when the target
    /// is the local player (what an NPC's bullet does to a player is decided on that player's screen).
    fn npc_combat_apply(&mut self, local: usize) {
        let incoming: Vec<(u16, u32, u8, u8, u8)> = super::AMBIENT_COMBAT_IN.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
        let following = { let h = AMBIENT_HOST.load(Relaxed); h & 0xff != 0 && h & 0x100 == 0 };
        if !following {
            self.amb_combat.clear();
            self.amb_combat_shots.clear();
            return;
        }
        let n_bullet = self.native(N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY);
        let (n_force_fire, n_blanks, n_inf_ammo, n_shooting) = (
            self.native(N_TASK_FORCE_FIRE_AT_ENTITY_WHILE_AIMING),
            self.native(N_SET_PED_CHANCE_OF_FIRING_BLANKS),
            self.native(N_SET_PED_INFINITE_AMMO_CLIP),
            self.native(N_IS_PED_SHOOTING),
        );
        let my_id = LOCAL_ID.load(Relaxed) as u8;
        // Proof for the fire task: armed copies the title says are firing this tick.
        if let Some(n) = n_shooting {
            for key in self.amb_combat.keys() {
                if let Some((a, _, _, _)) = self.amb_peds.get(key).filter(|(a, _, _, _)| a.live() && a.weapon_shown != 0) {
                    // SAFETY: a live ped; the native checks the component it reads (fn 0x2144960).
                    if unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(a.ptr))), 1).bool() } {
                        NPC_COPY_SHOOTING_TICKS.fetch_add(1, Relaxed);
                    }
                }
            }
        }
        // Test (`copyfire N`): as if the host had reported N more shots from every armed copy.
        let test = std::mem::take(&mut self.test_copy_fire);
        let incoming: Vec<(u16, u32, u8, u8, u8)> = incoming
            .into_iter()
            .chain(self.amb_combat.iter().filter(|_| test > 0).map(|(k, (w, t, f, n))| (*k, *w, *t, *f, n.wrapping_add(test))))
            .collect();
        for (key, weapon, target, flags, shots) in incoming {
            if weapon == 0 {
                self.amb_combat.remove(&key);
                self.amb_combat_shots.remove(&key);
                continue;
            }
            self.amb_combat.insert(key, (weapon, target, flags, shots));
            NPC_COMBAT_HEARD.fetch_add(1, Relaxed);
            let played = self.amb_combat_shots.insert(key, shots);
            let fresh = played.map_or(0, |p| shots.wrapping_sub(p)).min(4);
            let Some((copy, shown)) = self.amb_peds.get(&key).filter(|(a, _, _, _)| a.live()).map(|(a, _, _, _)| (a.ptr, a.weapon_shown)) else { continue };
            // The copy fires its own gun for as long as the shots take: the title's "force fire while aiming"
            // (fn 0x44E77E0: needs the gun task 0x152 the aim task above gives it; sets its target entity,
            // the firing pattern and a fire time in ms). Blanks, so the firing animation, flash and sound
            // play and the only bullets are the ones below. The tester (0.0.63): officers shooting at
            // another player show no firing animation on the client.
            if fresh > 0 && shown != 0 && npc_fire_task() {
                let target_ptr = if target == my_id { Some(local) } else { self.actors.get(&target).filter(|b| b.live()).map(|b| b.ptr) };
                // SAFETY: live peds; the worker checks the ped's task component itself (fn 0x4EACC20).
                if let (Some(n), Some(tp), true) = (n_force_fire, target_ptr, unsafe { ped_has_tasks(copy) }) {
                    unsafe {
                        let hc = Handle(engine::script_handle(copy));
                        if let Some(nb) = n_blanks {
                            cmd::invoke(nb, Args::new().handle(hc).f32(1.0).f32(1.0), 0);
                        }
                        if let Some(na) = n_inf_ammo {
                            cmd::invoke(na, Args::new().handle(hc).bool(true), 0);
                        }
                        cmd::invoke(n, Args::new().handle(hc).handle(Handle(engine::script_handle(tp))).i32(450 * fresh as i32).u32(FIRING_PATTERN_BURST).bool(false), 0);
                    }
                    NPC_FIRE_TASKS.fetch_add(1, Relaxed);
                }
            }
            let (Some(f), true) = (n_bullet, fresh > 0 && shown != 0) else { continue };
            // SAFETY: live peds; the bullet native as for players' shots (A78).
            unsafe {
                let at = engine::position(copy);
                let aim = if target == my_id {
                    Some(engine::position(local))
                } else {
                    self.actors.get(&target).filter(|b| b.live()).map(|b| engine::position(b.ptr))
                };
                let aim = aim.unwrap_or_else(|| {
                    let h = engine::heading(copy);
                    Vec3::new(at.x - h.sin() * 30.0, at.y + h.cos() * 30.0, at.z)
                });
                let d = Vec3::new(aim.x - at.x, aim.y - at.y, 0.0);
                let len = (d.x * d.x + d.y * d.y).sqrt().max(0.1);
                let (fx, fy) = (d.x / len, d.y / len);
                let from = Vec3::new(at.x + fx * 0.6 + fy * 0.2, at.y + fy * 0.6 - fx * 0.2, at.z + 0.45);
                for i in 0..fresh {
                    // Spread: up to 0.45 m off the chest, different for each bullet (no random source needed).
                    let n = NPC_SHOTS_PLAYED.fetch_add(1, Relaxed) as f32 + i as f32;
                    let (sx, sz) = ((n * 2.399).sin() * 0.45, (n * 1.618).cos() * 0.35);
                    let to = Vec3::new(aim.x + fy * sx, aim.y - fx * sx, aim.z + 0.35 + sz);
                    let damage = if target == my_id { npc_bullet_damage() } else { 0 };
                    cmd::invoke(
                        f,
                        Args::new().vec3(from).vec3(to).i32(damage).bool(true).u32(shown).handle(Handle::NONE).bool(true).f32(-1.0).bool(false).handle(Handle::NONE).handle(Handle::NONE),
                        0,
                    );
                }
            }
        }
        self.amb_combat.retain(|k, _| self.amb_peds.contains_key(k));
        self.amb_combat_shots.retain(|k, _| self.amb_combat.contains_key(k));
    }

    /// A116 (world host only): NPCs do not react to another player's gunfire, because on this game that
    /// player is a ped we made and its shots are ownerless bullets; the title's AI gets none of the events
    /// its own player raises. So the NPCs on foot within 30 m of a shot we played are given the title's
    /// flee task away from that player's body (up to 12 per shot, each at most once in 15 s). The other
    /// players see it through the copies. `REVIVED_NPC_SCARE=0` turns it off.
    fn scare_npcs(&mut self, local: usize) {
        let scares = std::mem::take(&mut self.scares);
        let aims = std::mem::take(&mut self.aim_scares);
        static ON: OnceLock<bool> = OnceLock::new();
        if (scares.is_empty() && aims.is_empty()) || AMBIENT_HOST.load(Relaxed) & 0x100 == 0 || !*ON.get_or_init(|| std::env::var("REVIVED_NPC_SCARE").map_or(true, |v| v != "0")) {
            return;
        }
        let Some(n_flee) = self.native(N_TASK_FLEE_PED) else { return };
        let bodies: Vec<usize> = self.actors.values().filter(|a| a.live()).map(|a| a.ptr).collect();
        self.scared.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        // A gun pointed their way by another player: the NPCs on foot within 12 m in front of that player's
        // body (inside about 35 degrees of where it faces) run, as they do from the local player's gun.
        for (body, at, heading) in aims {
            if !bodies.contains(&body) {
                continue;
            }
            let from = Handle(unsafe { engine::script_handle(body) });
            let (fx, fy) = (-heading.sin(), heading.cos());
            let mut n = 0;
            for ped in engine::Pool::Peds.live() {
                if n >= 6 {
                    break;
                }
                if ped == local || bodies.contains(&ped) || !super::puppet::human_ped(ped) {
                    continue;
                }
                // SAFETY: live peds with the task component (checked); the flee native as below.
                unsafe {
                    let to = engine::position(ped);
                    let (dx, dy) = (to.x - at.x, to.y - at.y);
                    let d = (dx * dx + dy * dy).sqrt();
                    if !(0.5..=12.0).contains(&d) || (dx * fx + dy * fy) / d < 0.82 || (to.z - at.z).abs() > 3.0 {
                        continue;
                    }
                    if engine::ped_vehicle(ped).is_some() || engine::death_state(ped) != g::death_state::ALIVE || !ped_has_tasks(ped) {
                        continue;
                    }
                    let id = engine::entity_id(ped);
                    if self.scared.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
                        continue;
                    }
                    cmd::invoke(n_flee, Args::new().handle(Handle(engine::script_handle(ped))).handle(from).i32(0).i32(0), 0);
                    self.scared.insert(id, Instant::now());
                    NPC_SCARED_BY_AIM.fetch_add(1, Relaxed);
                    n += 1;
                }
            }
        }
        let mut seen: Vec<usize> = Vec::new();
        for (body, at) in scares {
            if seen.contains(&body) || !bodies.contains(&body) {
                continue;
            }
            seen.push(body);
            let from = Handle(unsafe { engine::script_handle(body) });
            let mut n = 0;
            for ped in engine::Pool::Peds.live() {
                if n >= 12 {
                    break;
                }
                if ped == local || bodies.contains(&ped) || !super::puppet::human_ped(ped) {
                    continue;
                }
                unsafe {
                    if engine::ped_vehicle(ped).is_some() || engine::position(ped).distance(at) > 30.0 || engine::death_state(ped) != g::death_state::ALIVE || !ped_has_tasks(ped) {
                        continue;
                    }
                    let id = engine::entity_id(ped);
                    if self.scared.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
                        continue;
                    }
                    // TASK_FLEE_PED(ped, from, int, flags): handler 0x44C5260 → fn 0x44E8D00; the two numbers are
                    // a value set on the task and a flag word (fn 0x5B4DBC0 tests its bits), both left at 0.
                    cmd::invoke(n_flee, Args::new().handle(Handle(engine::script_handle(ped))).handle(from).i32(0).i32(0), 0);
                    self.scared.insert(id, Instant::now());
                    NPC_SCARED.fetch_add(1, Relaxed);
                    n += 1;
                }
            }
        }
    }

    /// A113: weather. Once a second the title's weather state is read (GET_CURR_WEATHER_STATE: the two types
    /// it blends and how far) for the session to report; the authority's state, when one has arrived, is
    /// set with SET_CURR_WEATHER_STATE if ours differs (a type, or the blend by more than 0.03).
    /// `REVIVED_WEATHER_SYNC=0` turns it off.
    fn weather_sync(&mut self) {
        static ON: OnceLock<bool> = OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("REVIVED_WEATHER_SYNC").map_or(true, |v| v != "0")) {
            return;
        }
        if self.weather_read.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.weather_read = Some(Instant::now());
        let (Some(get), Some(set)) = (self.native(N_GET_CURR_WEATHER_STATE), self.native(N_SET_CURR_WEATHER_STATE)) else { return };
        let (mut prev, mut next, mut blend) = (0u32, 0u32, 0f32);
        // SAFETY: the handler passes its three arguments on as pointers the title writes a u32, a u32 and an
        // f32 through (handler 0x3E889D0 → fn 0x3EAF0F0); ours live across the call.
        unsafe {
            cmd::invoke(get, Args::new().u64(&mut prev as *mut u32 as u64).u64(&mut next as *mut u32 as u64).u64(&mut blend as *mut f32 as u64), 0);
        }
        if !blend.is_finite() {
            return;
        }
        let want = super::WEATHER_IN.lock().ok().and_then(|mut w| w.take());
        if let Some((p, n, b)) = want {
            if p != prev || n != next || (b - blend).abs() > 0.03 {
                unsafe { cmd::invoke(set, Args::new().u32(p).u32(n).f32(b).bool(true), 0) };
                WEATHER_SETS.fetch_add(1, Relaxed);
                (prev, next, blend) = (p, n, b);
            }
        }
        if let Ok(mut w) = super::LOCAL_WEATHER.lock() {
            *w = Some((prev, next, blend));
        }
    }

    /// A109 (host): the activity word for one of our real peds (scenario type, gait, phone/item/talking).
    fn ped_act_of(&mut self, ped: usize) -> (f32, f32) {
        if !unsafe { ped_has_tasks(ped) } {
            return (0.0, 0.0);
        }
        let hd = Handle(unsafe { engine::script_handle(ped) });
        let q = |w: &mut World, hash: u64, extra: Option<bool>| -> Option<viper_rt::command::Results> {
            let f = w.native(hash)?;
            let mut a = Args::new();
            a.handle(hd);
            if let Some(b) = extra {
                a.bool(b);
            }
            Some(unsafe { cmd::invoke(f, &a, 1) })
        };
        let yes = |w: &mut World, hash: u64, extra: Option<bool>| q(w, hash, extra).is_some_and(|r| r.bool());
        let in_scn = yes(self, N_IS_PED_ACTIVE_IN_SCENARIO, Some(false));
        let scenario = if in_scn { q(self, N_GET_SCENARIO_POINT_TYPE_PED_IS_USING, None).map_or(0, |r| r.u32()) } else { 0 };
        let mut flags = 0;
        if yes(self, N_IS_PED_RUNNING_MOBILE_PHONE_TASK, Some(false)) {
            flags |= act::PHONE;
        }
        if yes(self, N_IS_PED_RUNNING_TASK_ITEM_INTERACTION, Some(false)) {
            flags |= act::ITEM;
        }
        if yes(self, N_IS_PED_IN_ANY_CONVERSATION, Some(false)) {
            flags |= act::TALKING;
        }
        if in_scn {
            flags |= act::IN_SCENARIO;
        }
        // A123 (the tester's c93-105 marks 1 and 2: a guard on his knees and a clerk crouched in a corner on
        // his screen, both standing on the other): `_IS_PED_COWERING` said no for all of them, and for peds
        // given the cower task. What the title runs is in the ped's task list: 130 is the cower task
        // (`TASK_COWER` put it there), 366 the intimidated task (the guard had 366, 358 and 367; the title's
        // own `_IS_PED_INTIMIDATED`, fn 0x5E8F0E0, looks for 366 in this list).
        let tasks = unsafe { ped_task_list(ped) };
        let runs = |t: u16| tasks.iter().any(|x| x.0 == t && x.3);
        if runs(TASK_TYPE_COWER) || yes(self, N_IS_PED_COWERING, None) {
            flags |= act::COWER;
        }
        if runs(TASK_TYPE_INTIMIDATED) {
            flags |= act::SURRENDER;
        }
        // c93-121: these types ran on most peds in the store (the copies turned 627 times in a minute): off until
        // the real "telling off" task is known. `REVIVED_CONFRONT=1` turns it on.
        if confront_on() && TASK_TYPES_CONFRONT.iter().any(|t| runs(*t)) {
            flags |= act::CONFRONT;
        }
        // Down but alive: the title's own "downed" death state (4: knocked out, incapacitated), writhing, or
        // a ragdoll (knocked over).
        // A123 (c93-87-dry): death state 3 is down as well: a ped a bullet left lying, alive, with the title
        // not yet calling it dying. It was reported as neither down nor dead, and its copy got up and walked
        // (the tester's c93-71 m26: "the dead npc gets up and walks around for client").
        let ds = unsafe { engine::death_state(ped) };
        if (ds >= 3 && ds < g::death_state::DYING) || (unsafe { ped_has_writhe(ped) } && yes(self, N_IS_PED_IN_WRITHE, None)) || yes(self, N_IS_PED_RAGDOLL, None) {
            flags |= act::DOWN;
        }
        let mbr = q(self, N_GET_PED_DESIRED_MOVE_BLEND_RATIO, None).map_or(0.0, |r| r.f32());
        ped_act_pack(PedAct { scenario, mbr: if mbr.is_finite() { mbr } else { 0.0 }, flags })
    }

    /// A116: the police within 120 m as this game has them (the title's own peds or, with `copies`, our
    /// copies of the host's): where, in a car or not, what the weapon readers say, who the target is, the
    /// task list. For finding out what a police ped that goes after a player looks like to the readers.
    pub(super) fn law_scan(&mut self, local: usize, copies: bool) -> Vec<String> {
        let (Some(n_group), Some(n_target)) = (self.native(N_GET_PED_RELATIONSHIP_GROUP_HASH), self.native(N_GET_CURRENT_TARGET_FOR_PED)) else { return vec!["native missing".into()] };
        let n_shooting = self.native(N_IS_PED_SHOOTING);
        let bodies: Vec<(u8, usize)> = self.actors.iter().map(|(id, a)| (*id, a.ptr)).collect();
        let mine: Vec<(u16, usize)> = self.amb_peds.iter().map(|(k, (a, _, _, _))| (*k, a.ptr)).collect();
        let mut out = Vec::new();
        // SAFETY: live pool peds; natives only on peds with the task and health components.
        unsafe {
            let me = engine::position(local);
            for ped in engine::Pool::Peds.live() {
                let copy_key = mine.iter().find(|(_, p)| *p == ped).map(|(k, _)| *k);
                if ped == local || bodies.iter().any(|(_, b)| *b == ped) || copy_key.is_some() != copies || !super::puppet::human_ped(ped) {
                    continue;
                }
                let d = engine::position(ped).distance(me);
                if d > 120.0 || !ped_has_tasks(ped) {
                    continue;
                }
                let hd = Handle(engine::script_handle(ped));
                let group = cmd::invoke(n_group, Args::new().handle(hd), 1).u32();
let full = ped_has_health(ped);
                let model = engine::model_of(ped) as u32;
                let hud = engine::held_weapon(ped) as u64 & 0x1_ffff_ffff;
                let item = held_item(ped);
                // Police by group; armed peds of any group are listed too (who else has a gun out?).
                let armed = item != 0 && item != UNARMED && engine::weapon_exists(item);
                if group != REL_GROUP_COP && !armed {
                    continue;
                }
                let t = cmd::invoke(n_target, Args::new().handle(hd), 2).handle();
                let tp = if t.is_none() { 0 } else { cmd::entity_from_handle(t) };
                let who = if tp == 0 { "none".to_string() } else if tp == local { "me".to_string() } else if let Some((id, _)) = bodies.iter().find(|(_, b)| *b == tp) { format!("player{id}") } else { "other".to_string() };
                let shooting = n_shooting.is_some_and(|n| cmd::invoke(n, Args::new().handle(hd), 1).bool());
                let tasks: Vec<String> = ped_task_list(ped).iter().filter(|t| t.3).map(|t| t.0.to_string()).collect();
                out.push(format!(
                    "law #{:04x} m={model:08x} grp={group:08x} d={d:.0} in_car={} health_comp={full} dead={} hud={hud:x} item={item:08x} slots={:x?} armed={armed} target={who} shooting={shooting} tasks=[{}]",
                    copy_key.map_or(engine::entity_id(ped) & 0xffff, u32::from), engine::ped_vehicle(ped).is_some(), engine::death_state(ped), equip_slots(ped), tasks.join(" ")
                ));
            }
        }
        out.truncate(10);
        out
    }

    /// A109: what the NPCs around us are doing, read from the title: each ped's active task list (see
    /// `ped_task_list`) and the answers of the title's own script queries (scenario in use and its type,
    /// phone task, item interaction, group, conversation, carried entity, gait). One line per ped for the
    /// `n` nearest on foot, then a count of every task type seen within 100 m (on foot and in cars).
    pub(super) fn ped_scan(&mut self, local: usize, n: usize, copies: bool) -> Vec<String> {
        let me = unsafe { engine::position(local) };
        let ours: Vec<usize> = self.actors.values().map(|a| a.ptr).chain(self.amb_peds.values().map(|(a, _, _, _)| a.ptr)).collect();
        let mut peds: Vec<(f32, usize)> = engine::Pool::Peds
            .live()
            .into_iter()
            .filter(|p| *p != local && super::puppet::human_ped(*p) && if copies { self.amb_peds.values().any(|(a, _, _, _)| a.ptr == *p) } else { !ours.contains(p) })
            .map(|p| (unsafe { engine::position(p) }.distance(me), p))
            .filter(|(d, _)| *d <= 100.0)
            .collect();
        // Our copies are listed under the host's key, so a line here pairs with the host's line for that ped.
        let key_of = |w: &World, p: usize| if copies { w.amb_peds.iter().find(|(_, (a, _, _, _))| a.ptr == p).map_or(0, |(k, _)| *k as u32) } else { (unsafe { engine::entity_id(p) }) & 0xffff };
        peds.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut hist_foot: BTreeMap<u16, u32> = BTreeMap::new();
        let mut hist_car: BTreeMap<u16, u32> = BTreeMap::new();
        let (mut foot, mut in_cars) = (0u32, 0u32);
        let mut out = Vec::new();
        let mut shown = 0;
        for (d, ped) in &peds {
            let in_car = unsafe { engine::ped_vehicle(*ped) }.is_some();
            let tasks = unsafe { ped_task_list(*ped) };
            let h = if in_car { &mut hist_car } else { &mut hist_foot };
            for (t, _, _, on) in &tasks {
                if *on {
                    *h.entry(*t).or_default() += 1;
                }
            }
            if in_car {
                in_cars += 1;
                continue;
            }
            foot += 1;
            if shown >= n {
                continue;
            }
            shown += 1;
            if !unsafe { ped_has_tasks(*ped) } {
                out.push(format!("ped #{:04x} m={:08x} d={d:.0} no task component: not queried", key_of(self, *ped), unsafe { engine::model_of(*ped) } as u32));
                continue;
            }
            let hd = Handle(unsafe { engine::script_handle(*ped) });
            let q = |w: &mut World, hash: u64, extra: Option<bool>| -> Option<viper_rt::command::Results> {
                let f = w.native(hash)?;
                let mut a = Args::new();
                a.handle(hd);
                if let Some(b) = extra {
                    a.bool(b);
                }
                Some(unsafe { cmd::invoke(f, &a, 1) })
            };
            let b = |w: &mut World, hash: u64, extra: Option<bool>| q(w, hash, extra).map_or('?', |r| if r.bool() { '1' } else { '0' });
            let scn: String = [
                b(self, N_IS_PED_USING_ANY_SCENARIO, Some(false)),
                b(self, N_IS_PED_USING_ANY_SCENARIO, Some(true)),
                b(self, N_IS_PED_ACTIVE_IN_SCENARIO, Some(false)),
                b(self, N_IS_PED_ACTIVE_IN_SCENARIO, Some(true)),
                b(self, N_PED_HAS_USE_SCENARIO_TASK, None),
                b(self, N_PED_IS_IN_SCENARIO_BASE, None),
            ]
            .iter()
            .collect();
            let scn_type = q(self, N_GET_SCENARIO_POINT_TYPE_PED_IS_USING, None).map_or(0, |r| r.u32());
            let phone: String = [b(self, N_IS_PED_RUNNING_MOBILE_PHONE_TASK, Some(false)), b(self, N_IS_PED_RUNNING_MOBILE_PHONE_TASK, Some(true))].iter().collect();
            let item: String = [b(self, N_IS_PED_RUNNING_TASK_ITEM_INTERACTION, Some(false)), b(self, N_IS_PED_RUNNING_TASK_ITEM_INTERACTION, Some(true))].iter().collect();
            // Only for a ped the title says runs an item interaction (the state query has no null check).
            let has_item = item.contains('1');
            let item_id = if has_item { [q(self, N_GET_ITEM_INTERACTION_ITEM_ID, Some(false)).map_or(0, |r| r.u32()), q(self, N_GET_ITEM_INTERACTION_ITEM_ID, Some(true)).map_or(0, |r| r.u32())] } else { [0, 0] };
            let item_state = if has_item { q(self, N_GET_ITEM_INTERACTION_STATE, None).map_or(0, |r| r.u32()) } else { 0 };
            let grp = q(self, N_GET_PED_GROUP_INDEX, None).map_or(0, |r| r.u64());
            let in_grp: String = [b(self, N_IS_PED_IN_GROUP, Some(false)), b(self, N_IS_PED_IN_GROUP, Some(true))].iter().collect();
            let conv: String = [b(self, N_IS_PED_IN_ANY_CONVERSATION, Some(false)), b(self, N_IS_PED_IN_ANY_CONVERSATION, Some(true))].iter().collect();
            let carry = q(self, N_GET_FIRST_ENTITY_PED_IS_CARRYING, None).map_or(0, |r| r.u64());
            let mbr = q(self, N_GET_PED_DESIRED_MOVE_BLEND_RATIO, None).map_or(-1.0, |r| r.f32());
            let gait: String = [b(self, N_IS_PED_STILL, None), b(self, N_IS_PED_WALKING, None), b(self, N_IS_PED_RUNNING, None)].iter().collect();
            let down: String = [if unsafe { ped_has_writhe(*ped) } { b(self, N_IS_PED_IN_WRITHE, None) } else { '-' }, b(self, N_IS_PED_RAGDOLL, None), b(self, N_WAS_PED_KNOCKED_OUT, None), b(self, N_IS_PED_GETTING_UP, None), b(self, N_IS_PED_FATALLY_INJURED, None)].iter().collect();
            let dstate = unsafe { engine::death_state(*ped) };
            let v = unsafe { engine::velocity(*ped) }.map_or(0.0, |v| v.x.hypot(v.y));
            let at = unsafe { engine::position(*ped) };
            let list: Vec<String> = tasks.iter().map(|(t, tree, lvl, on)| format!("{t}.{tree}.{lvl}{}", if *on { "" } else { "-" })).collect();
            // A123: cowering / intimidated as the title answers, and for a copy what its host reports.
            let fear: String = [b(self, N_IS_PED_COWERING, None), b(self, N_IS_PED_INTIMIDATED, None)].iter().collect();
            let host_act = if copies { self.amb_peds.values().find(|(a, _, _, _)| a.ptr == *ped).map_or(0, |(_, e, _, _)| ped_act(e).flags) } else { 0 };
            out.push(format!(
                "ped #{:04x} m={:08x} at=({:.1},{:.1},{:.1}) h={:.2} d={d:.0} v={v:.2} mbr={mbr:.2} still/walk/run={gait} writhe/ragdoll/was_ko/getting_up/fatal={down} death_state={dstate} cower/intim={fear} host_act={host_act:02x} scn={scn} scn_type={scn_type:08x} phone={phone} item={item} item_id=[{:08x},{:08x}] item_state={item_state:08x} grp={grp:x} in_grp={in_grp} conv={conv} carry={carry:x} tasks=[{}]",
                key_of(self, *ped),
                unsafe { engine::model_of(*ped) } as u32,
                at.x, at.y, at.z,
                unsafe { engine::heading(*ped) },
                item_id[0], item_id[1],
                list.join(" ")
            ));
        }
        let fmt = |h: &BTreeMap<u16, u32>| h.iter().map(|(t, c)| format!("{t}x{c}")).collect::<Vec<_>>().join(" ");
        out.push(format!("task_types on_foot({foot})=[{}] in_car({in_cars})=[{}]", fmt(&hist_foot), fmt(&hist_car)));
        out
    }

    /// A118 (area hosting): this game now hosts the area it is in, after following another player's world.
    /// The copies it has of that player's NPCs, traffic and parked cars become its own: walkers get the title's
    /// wander task, drivers its drive-wander task, peds in a scenario, down or dead stay as they are. From the
    /// next scan they are reported to the players who follow us like any other NPC here.
    fn adopt_copies(&mut self) {
        let (n_wander, n_drive, n_visible) =
            (self.native(N_TASK_WANDER_STANDARD), self.native(N_TASK_VEHICLE_DRIVE_WANDER), self.native(N_SET_ENTITY_VISIBLE));
        let scn = std::mem::take(&mut self.amb_ped_scn);
        let (mut walkers, mut drivers, mut in_scn, mut still, mut lost) = (0u32, 0u32, 0u32, 0u32, 0u32);
        for (key, (mut a, e, _, _)) in std::mem::take(&mut self.amb_peds) {
            if !a.live() {
                a.release_outfit();
                lost += 1;
                continue;
            }
            // SAFETY: a live ped of ours; natives as the title declares them (ped and vehicle handles).
            unsafe {
                let h = Handle(engine::script_handle(a.ptr));
                if !a.dressed {
                    // A115: a copy that never got its clothes is not kept as one of our NPCs (it would be
                    // a bare model here and on every follower's screen); the title makes a new ped.
                    a.release_outfit();
                    engine::delete_ped(a.ptr);
                    lost += 1;
                    continue;
                }
                if a.pinned {
                    // Hidden until dressed (A115): shown now.
                    a.pinned = false;
                    if let Some(n) = n_visible {
                        cmd::invoke(n, Args::new().handle(h).bool(true), 0);
                    }
                }
                if engine::death_state(a.ptr) != 0 || e.flags & revived_proto::ambient_flags::DEAD != 0 {
                    still += 1;
                } else if let Some(car) = engine::ped_vehicle(a.ptr) {
                    if let Some(n) = n_drive {
                        let speed = (e.vel[0] * e.vel[0] + e.vel[1] * e.vel[1]).sqrt().clamp(8.0, 20.0);
                        cmd::invoke(n, Args::new().handle(h).handle(Handle(engine::script_handle(car))).f32(speed).u32(DRIVE_STYLE_NORMAL).bool(false), 0);
                    }
                    drivers += 1;
                } else if scn.contains_key(&key) {
                    in_scn += 1;
                } else {
                    // c93-53: the title's task helper reads components unchecked; a ped without them is left as it is.
                    if let Some(n) = n_wander.filter(|_| ped_claimable(a.ptr)) {
                        cmd::invoke(n, Args::new().handle(h).f32(10.0).i32(10), 0);
                    }
                    walkers += 1;
                }
            }
            self.handed_peds.push(a);
        }
        let (mut cars, mut parked) = (0u32, 0u32);
        for (_, (car, _, _)) in std::mem::take(&mut self.amb_cars) {
            if car.live() {
                cars += 1;
                self.handed_cars.push(car);
            } else {
                car.remove();
            }
        }
        for (_, (car, _, _)) in std::mem::take(&mut self.amb_parked) {
            if car.live() && !car.adopted {
                parked += 1;
                self.handed_cars.push(car);
            } else {
                car.remove();
            }
        }
        self.forget_host_keys();
        HANDOVERS.fetch_add(1, Relaxed);
        if let Ok(mut n) = HANDOVER_NOTE.lock() {
            *n = format!("took_over walkers={walkers} drivers={drivers} in_scenario={in_scn} down_or_dead={still} gone={lost} cars={cars} parked={parked}");
        }
    }

    /// A118: our own live ped of `model` nearest to `at` within [`CLAIM_PED_M`] (seated in a vehicle or not, as asked) that
    /// is nobody's yet, as an `Actor`: one we took over earlier keeps its record, any other gets a new one
    /// marked dressed (the title dressed it).
    fn claim_ped(&mut self, model: u32, at: Vec3, in_car: bool, now: Instant) -> Option<Actor> {
        let local = engine::local_ped();
        let taken: Vec<usize> = self.actors.values().map(|a| a.ptr).chain(self.amb_peds.values().map(|(a, _, _, _)| a.ptr)).chain(self.amb_swap.values().map(|s| s.0)).chain(std::iter::once(local)).collect();
        self.swap_candidate = None;
        // SAFETY: live pool peds; positions and models are plain reads.
        let ptr = unsafe {
            engine::Pool::Peds
                .live()
                .into_iter()
                .filter(|p| !taken.contains(p) && super::puppet::human_ped(*p) && engine::model_of(*p) as u32 == model && engine::ped_vehicle(*p).is_some() == in_car)
                .map(|p| (engine::position(p).distance(at), p))
                .min_by(|a, b| a.0.total_cmp(&b.0))
        };
        // Why a ped is not matched (c93-54: 6 of 60 were): counted per entity and try, with the distance of the
        // nearest own ped of that model, for the `area` test line.
        let Some((d, ptr)) = ptr else {
            CLAIM_MISS.0.fetch_add(1, Relaxed);
            return None;
        };
        if d > CLAIM_PED_M {
            CLAIM_MISS.1.fetch_add(1, Relaxed);
            CLAIM_MISS.3.fetch_add((d.min(200.0) * 10.0) as u64, Relaxed);
            return None;
        }
        // c93-53: a ped without the components the copy code asks about stays the title's own.
        if !unsafe { ped_claimable(ptr) } {
            // c93-60/61: 46-47 of about 60 tries ended here, all on a ped without the task component and the
            // two next to it: the title keeps its pedestrians away from the camera in a simplified form that
            // cannot be driven as a copy (making one a mission entity changed nothing: made_fit=0). Such a
            // ped is paired with the new host's instead: it stays until the copy made for it is dressed,
            // then the copy takes its place on its spot (`swap_tick`).
            // SAFETY: a live pool ped; the lookups are checked by their first bytes.
            unsafe {
                if !ped_has_tasks(ptr) {
                    CLAIM_LACKS[0].fetch_add(1, Relaxed);
                }
                for i in 0..4 {
                    if !ped_comp(i, ptr) {
                        CLAIM_LACKS[i + 1].fetch_add(1, Relaxed);
                    }
                }
            }
            CLAIM_MISS.2.fetch_add(1, Relaxed);
            self.swap_candidate = engine::Pool::Peds.slot_of(ptr).map(|g| (ptr, g));
            return None;
        }
        if let Some(i) = self.handed_peds.iter().position(|a| a.ptr == ptr) {
            return Some(self.handed_peds.swap_remove(i));
        }
        let generation = engine::Pool::Peds.slot_of(ptr)?;
        Some(Actor {
            ptr,
            generation,
            outfit: None,
            outfit_applied: None,
            origin: at,
            last_goal: None,
            off_since: None,
            high_since: Some(now - Duration::from_secs(30)),
            high_fixed: None,
            pinned: false,
            was_jump: false,
            was_climb: false,
            arm_check: None,
            arm_retries: 0,
            aim_at: None,
            held: None,
            dressed: true,
            killed: None,
            own_outfit: false,
            weapon_shown: 0,
            arming: None,
            ammo_seen: None,
            health_seen: None,
            aim: None,
        })
    }

    /// A118: as `claim_ped`, for a vehicle (within 4 m).
    fn claim_car(&mut self, model: u32, at: Vec3, now: Instant) -> Option<Car> {
        let taken: Vec<usize> = self
            .cars
            .values()
            .map(|c| c.ptr)
            .chain(self.parked.iter().map(|c| c.ptr))
            .chain(self.local_cars.iter().copied())
            .chain(self.amb_cars.values().map(|(c, _, _)| c.ptr))
            .chain(self.amb_parked.values().map(|(c, _, _)| c.ptr))
            .collect();
        // SAFETY: live pool vehicles; positions and models are plain reads.
        let ptr = unsafe {
            let mine = engine::ped_vehicle(engine::local_ped());
            engine::Pool::Vehicles
                .live()
                .into_iter()
                .filter(|v| !taken.contains(v) && Some(*v) != mine && engine::model_of(*v) as u32 == model)
                .map(|v| (engine::position(v).distance(at), v))
                .filter(|(d, _)| *d <= 4.0)
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, v)| v)
        }?;
        if let Some(i) = self.handed_cars.iter().position(|c| c.ptr == ptr) {
            return Some(self.handed_cars.swap_remove(i));
        }
        let old = now - Duration::from_secs(60);
        Some(Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: Some(old), finished: true, ptr, model, params: None, born: old, awake: true, seated: false, adopted: false, started: true, last_heading: None })
    }

    /// A118: we follow a different host than before. Its keys are its own: every copy of the old host's goes.
    fn drop_copies(&mut self) {
        let mut n = 0u32;
        for (_, (mut a, _, _, _)) in std::mem::take(&mut self.amb_peds) {
            a.release_outfit();
            if a.live() {
                // SAFETY: a live ped we made.
                unsafe { engine::delete_ped(a.ptr) };
            }
            n += 1;
        }
        for (_, (car, _, _)) in std::mem::take(&mut self.amb_cars).into_iter().chain(std::mem::take(&mut self.amb_parked)) {
            car.remove();
            n += 1;
        }
        self.forget_host_keys();
        if let Ok(mut note) = HANDOVER_NOTE.lock() {
            *note = format!("new_host dropped={n}");
        }
    }

    /// A118: what we kept per key of the host we followed means nothing under another host.
    fn forget_host_keys(&mut self) {
        self.amb_ped_scn.clear();
        self.amb_ped_kill_sent.clear();
        self.amb_ped_down_sent.clear();
        self.amb_ped_ko.clear();
        self.amb_ped_in.clear();
        self.veh_status_want.retain(|(id, key), _| *id != 0 || *key == 0);
        self.veh_look_want.retain(|(id, _), _| *id != 0);
        self.veh_preset_want.clear();
        if let Ok(mut q) = AMBIENT_IN.lock() {
            q.clear();
        }
    }

    /// A118: the copies we took over. Another player hosts here again: they go (that host's NPCs arrive as
    /// copies). Otherwise they stay until the game removes them or the player is 250 m away.
    fn handed_tick(&mut self, local: usize, suppress: bool) {
        if self.handed_peds.is_empty() && self.handed_cars.is_empty() {
            return;
        }
        // SAFETY: the local ped is live (checked by the caller); live entities below.
        let me = unsafe { engine::position(local) };
        let mut removed = 0u64;
        let mut keep = Vec::with_capacity(self.handed_peds.len());
        let ped_copies: Vec<usize> = self.amb_peds.values().map(|(a, _, _, _)| a.ptr).collect();
        for mut a in std::mem::take(&mut self.handed_peds) {
            if ped_copies.contains(&a.ptr) {
                continue;
            }
            if a.live() && !suppress && unsafe { engine::position(a.ptr) }.distance(me) <= 250.0 {
                keep.push(a);
                continue;
            }
            a.release_outfit();
            if a.live() && unsafe { engine::ped_vehicle(a.ptr) }.is_none() {
                unsafe { engine::delete_ped(a.ptr) };
            }
            removed += 1;
        }
        self.handed_peds = keep;
        let mut keep = Vec::with_capacity(self.handed_cars.len());
        let copies: Vec<usize> = self.amb_cars.values().chain(self.amb_parked.values()).map(|(c, _, _)| c.ptr).collect();
        for mut car in std::mem::take(&mut self.handed_cars) {
            car.params_cleanup();
            if copies.contains(&car.ptr) {
                // Matched to a parked car the new host reports: it is that copy now, not ours to remove.
                continue;
            }
            if car.live() && !suppress && unsafe { engine::position(car.ptr) }.distance(me) <= 250.0 {
                keep.push(car);
                continue;
            }
            car.remove();
            removed += 1;
        }
        self.handed_cars = keep;
        HANDED_REMOVED.fetch_add(removed, Relaxed);
    }

    /// A80 (with REVIVED_AMBIENT_PEDS): delete up to `max` of our own on-foot ambient peds within 150 m, since
    /// the host's arrive as copies. Never the player, our bodies or copies.
    /// A117 (0.0.87): our own ped `own` on foot, standing within 1 m of a copy of the host's ped of the same
    /// model, replaces that copy (keeps its key, report and state); the copy we made is deleted.
    fn own_takes_copy(&mut self, own: usize) -> bool {
        if !staff_claim_on() || !unsafe { ped_claimable(own) } {
            return false;
        }
        let (at, model) = unsafe { (engine::position(own), engine::model_of(own) as u32) };
        let Some(key) = self
            .amb_peds
            .iter()
            .filter(|(_, (a, e, _, _))| a.live() && e.model == model && unsafe { engine::ped_vehicle(a.ptr) }.is_none())
            .map(|(k, (a, _, _, _))| (unsafe { engine::position(a.ptr) }.distance(at), *k))
            .filter(|(d, _)| *d < 1.0)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, k)| k)
        else {
            return false;
        };
        let Some(generation) = engine::Pool::Peds.slot_of(own) else { return false };
        let Some((mut old, e, seen, extra)) = self.amb_peds.remove(&key) else { return false };
        let mut actor = old.clone_for(own, generation, at);
        // Dressed as the host's ped, as a new copy would be (the store may have dressed ours another way).
        if let Some(items) = super::AMBIENT_OUTFITS_IN.lock().ok().and_then(|m| m.get(&key).cloned()) {
            actor.dressed = false;
            actor.stream_items(&items);
        }
        old.release_outfit();
        if old.live() {
            unsafe { engine::delete_ped(old.ptr) };
        }
        self.amb_peds.insert(key, (actor, e, seen, extra));
        STAFF_CLAIMED.fetch_add(1, Relaxed);
        true
    }

    /// P4.7 (0.0.90): own ped `own` on foot within 1.5 m of a copy of the same model that has no shadow yet
    /// (store staff: c93-119/122 put ours 0.0-0.3 m from the host's copy) becomes that copy's shadow: hidden,
    /// walked through, not deleted.
    fn shadow_of(&mut self, own: usize) -> bool {
        if !rob_takeover_on() {
            return false;
        }
        let Some(generation) = engine::Pool::Peds.slot_of(own) else { return false };
        // SAFETY: live pool peds; plain reads.
        let (at, model) = unsafe { (engine::position(own), engine::model_of(own) as u32) };
        let Some(key) = self
            .amb_peds
            .iter()
            .filter(|(k, (a, e, _, _))| a.live() && e.model == model && !self.shadow.contains_key(k) && unsafe { engine::ped_vehicle(a.ptr) }.is_none())
            .map(|(k, (a, _, _, _))| (unsafe { engine::position(a.ptr) }.distance(at), *k))
            .filter(|(d, _)| *d < 1.5)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, k)| k)
        else {
            return false;
        };
        if let (Some(n_vis), Some(n_col)) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION)) {
            // SAFETY: a live pool ped.
            unsafe {
                let h = Handle(engine::script_handle(own));
                cmd::invoke(n_vis, Args::new().handle(h).bool(false), 0);
                cmd::invoke(n_col, Args::new().handle(h).bool(false).bool(false), 0);
            }
        }
        self.undeletable.remove(&own);
        self.staff_hidden.remove(&own);
        self.delete_tried.remove(&own);
        self.shadow.insert(key, (own, generation));
        SHADOWS_MADE.fetch_add(1, Relaxed);
        true
    }

    /// P4.7 (0.0.90): we host now (took the area over to rob a store, or our host left): each shadow comes back
    /// and its copy goes; our other own peds hidden as duplicates of copies are deleted (the copies become ours).
    fn unshadow(&mut self) {
        let (n_vis, n_col) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION));
        for (key, (ped, generation)) in std::mem::take(&mut self.shadow) {
            if engine::Pool::Peds.slot_of(ped) != Some(generation) {
                continue;
            }
            if let Some((mut copy, _, _, _)) = self.amb_peds.remove(&key) {
                copy.release_outfit();
                if copy.live() {
                    // SAFETY: our own copy, a live pool ped.
                    unsafe { engine::delete_ped(copy.ptr) };
                }
            }
            if let (Some(n_vis), Some(n_col)) = (n_vis, n_col) {
                // SAFETY: a live pool ped.
                unsafe {
                    let h = Handle(engine::script_handle(ped));
                    cmd::invoke(n_vis, Args::new().handle(h).bool(true), 0);
                    cmd::invoke(n_col, Args::new().handle(h).bool(true).bool(false), 0);
                }
            }
            self.own_hidden.remove(&ped);
            SHADOWS_BACK.fetch_add(1, Relaxed);
        }
        if rob_takeover_on() {
            let live = engine::Pool::Peds.live();
            for ped in std::mem::take(&mut self.own_hidden) {
                // SAFETY: a live pool ped of ours (never a copy or body: those are not in own_hidden). A script's
                // ped (not ambient: store staff) stays, hidden; deleting one under its script can stop the game.
                unsafe {
                    if live.contains(&ped) && engine::is_ambient(ped) {
                        engine::delete_ped(ped);
                    } else if live.contains(&ped) {
                        self.own_hidden.insert(ped);
                    }
                }
            }
        }
    }

    fn clear_local_walkers(&mut self, local: usize, max: usize) {
        let me = unsafe { engine::position(local) };
        let keep: Vec<usize> = self.actors.values().map(|a| a.ptr).chain(self.amb_peds.values().map(|(a, _, _, _)| a.ptr)).chain(self.amb_swap.values().map(|s| s.0)).collect();
        let live = engine::Pool::Peds.live();
        // Forget peds that are gone or whose pool slot is someone else now.
        self.delete_tried.retain(|p, (g, _)| engine::Pool::Peds.slot_of(*p) == Some(*g));
        self.undeletable.retain(|p, g| engine::Pool::Peds.slot_of(*p) == Some(*g) && !keep.contains(p));
        // P4.7: a shadow lasts while it and its copy do.
        let copy_keys: BTreeSet<u16> = self.amb_peds.iter().filter(|(_, (a, _, _, _))| a.live()).map(|(k, _)| *k).collect();
        self.shadow.retain(|k, (p, g)| copy_keys.contains(k) && engine::Pool::Peds.slot_of(*p) == Some(*g) && !keep.contains(p));
        let mut done = 0;
        // 0.0.89 (c93-121: the store's own clerk, made again on the copy's spot, stood there visible between
        // passes; the tester: "biggest issue seems to be that duplicate npc glitch"): every own ped within 40 m of
        // us is hidden and walked through at once, deleted or not yet.
        if let (Some(n_vis), Some(n_col)) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION)) {
            for &ped in &live {
                if ped == local || keep.contains(&ped) || !super::puppet::human_ped(ped) || self.own_hidden.contains(&ped) {
                    continue;
                }
                // SAFETY: a live pool ped.
                unsafe {
                    if engine::ped_vehicle(ped).is_some() || engine::position(ped).distance(me) > 40.0 {
                        continue;
                    }
                    let h = Handle(engine::script_handle(ped));
                    cmd::invoke(n_vis, Args::new().handle(h).bool(false), 0);
                    cmd::invoke(n_col, Args::new().handle(h).bool(false).bool(false), 0);
                }
                self.own_hidden.insert(ped);
                OWN_HIDDEN.fetch_add(1, Relaxed);
            }
            self.own_hidden.retain(|p| live.contains(p) && !keep.contains(p));
        }
        for ped in live {
            if done >= max {
                break;
            }
            if ped == local || keep.contains(&ped) || !super::puppet::human_ped(ped) {
                continue;
            }
            if unsafe { engine::ped_vehicle(ped) }.is_some() || unsafe { engine::position(ped) }.distance(me) > 150.0 {
                continue;
            }
            // P4.7 (0.0.90): our store staff under a copy are kept, hidden (see `shadow`).
            if self.shadow.values().any(|(p, _)| *p == ped) || self.shadow_of(ped) {
                continue;
            }
            // c93-125 (see `rogue_copy_tick`): a script's own ped (not ambient) is only hidden (the pass above), never
            // deleted from under its script.
            if rob_takeover_on() && !unsafe { engine::is_ambient(ped) } {
                continue;
            }
            if self.undeletable.contains_key(&ped) {
                continue;
            }
            if let Some((g, t)) = self.delete_tried.get(&ped).copied() {
                if t.elapsed() < Duration::from_secs(1) {
                    continue; // asked already; the game removes it shortly
                }
                self.delete_tried.remove(&ped);
                self.undeletable.insert(ped, g);
                WALKERS_UNDELETABLE.fetch_add(1, Relaxed);
                continue;
            }
            // c93-119: the store's staff stood exactly on their copies (same model, 0.0-0.1 m) for 40 s while
            // walkers_cleared rose by the full budget: deleted, the store made them again on the same spot. Our
            // own ped on a copy's spot with the copy's model becomes that copy (the copy we made goes): the store
            // keeps its ped, and there is one on the screen.
            if self.own_takes_copy(ped) {
                continue;
            }
            // 0.0.88: hidden, walked through and unarmed before the delete, so one the game makes again on the
            // same spot (store staff) is never seen or felt next to the copy, even for the half second until the
            // next pass.
            if let (Some(n_vis), Some(n_col)) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION)) {
                unsafe {
                    let h = Handle(engine::script_handle(ped));
                    cmd::invoke(n_vis, Args::new().handle(h).bool(false), 0);
                    cmd::invoke(n_col, Args::new().handle(h).bool(false).bool(false), 0);
                }
            }
            unsafe { engine::delete_ped(ped) };
            if let Some(g) = engine::Pool::Peds.slot_of(ped) {
                self.delete_tried.insert(ped, (g, Instant::now()));
            }
            done += 1;
            self.walkers_cleared += 1;
        }
        // Own peds the game keeps, standing where a copy of the host's stands (same job, maybe another model):
        // hidden and walked through, so there is one clerk on the screen. Only while that copy is there.
        let copies: Vec<Vec3> = self.amb_peds.values().filter(|(a, _, _, _)| a.live()).map(|(a, _, _, _)| unsafe { engine::position(a.ptr) }).collect();
        let (Some(n_vis), Some(n_col)) = (self.native(N_SET_ENTITY_VISIBLE), self.native(N_SET_ENTITY_COLLISION)) else { return };
        for (ped, _) in self.undeletable.clone() {
            // SAFETY: a live pool ped (checked by the retain above this tick).
            unsafe {
                let at = engine::position(ped);
                let covered = copies.iter().any(|c| c.distance(at) < 2.0);
                let hidden = self.staff_hidden.contains(&ped);
                if covered != hidden {
                    let h = Handle(engine::script_handle(ped));
                    cmd::invoke(n_vis, Args::new().handle(h).bool(!covered), 0);
                    cmd::invoke(n_col, Args::new().handle(h).bool(!covered).bool(false), 0);
                    if covered {
                        self.staff_hidden.insert(ped);
                        STAFF_HIDDEN.fetch_add(1, Relaxed);
                    } else {
                        self.staff_hidden.remove(&ped);
                    }
                }
            }
        }
        self.staff_hidden.retain(|p| self.undeletable.contains_key(p));
    }

    /// A80: delete up to `max` of our own moving/driven traffic cars within 150 m (and the peds in them),
    /// never the player's car or anything ReVIved made.
    fn clear_local_traffic(&mut self, local: usize, max: usize) {
        let me = unsafe { engine::position(local) };
        let mine = unsafe { engine::ped_vehicle(local) };
        let ours: Vec<usize> = self
            .cars
            .values()
            .map(|c| c.ptr)
            .chain(self.parked.iter().map(|c| c.ptr))
            .chain(self.test_cars.iter().map(|c| c.ptr))
            .chain(self.amb_cars.values().map(|(c, _, _)| c.ptr))
            .chain(self.amb_parked.values().map(|(c, _, _)| c.ptr))
            .chain(mine)
            .collect();
        let bodies: Vec<usize> = self.actors.values().map(|a| a.ptr).collect();
        let peds = engine::Pool::Peds.live();
        let mut done = 0;
        for car in engine::Pool::Vehicles.live() {
            if done >= max || ours.contains(&car) {
                continue;
            }
            if unsafe { engine::position(car) }.distance(me) > 150.0 {
                continue;
            }
            let inside: Vec<usize> = peds.iter().copied().filter(|p| unsafe { engine::ped_vehicle(*p) } == Some(car)).collect();
            if inside.iter().any(|p| *p == local || bodies.contains(p)) {
                continue;
            }
            let v = unsafe { engine::velocity(car) }.unwrap_or(Vec3::new(0.0, 0.0, 0.0));
            if inside.is_empty() && v.x * v.x + v.y * v.y + v.z * v.z < 0.25 {
                continue; // parked: the same on every PC
            }
            unsafe {
                for p in inside {
                    engine::delete_ped(p);
                }
                engine::delete_vehicle(car);
            }
            done += 1;
            self.traffic_cleared += 1;
        }
    }

    /// A106: the host's key is `entity_id & 0xffff`, so a key can come back for a different car. A copy whose
    /// model is not the sample's is that old car: remove it (traffic or parked) so the spawn path makes a fresh
    /// one, instead of steering the old copy to the new car's spot (A-2's test: cars at x=0 and x=8 became one
    /// car at x=4). Model 0 means "unknown" on either side and never counts as a change.
    fn drop_reused_key(&mut self, e: &revived_proto::AmbientEntity) {
        if !model_changed(self.amb_cars.get(&e.key).map(|s| s.0.model), e.model)
            && !model_changed(self.amb_parked.get(&e.key).map(|s| s.0.model), e.model)
        {
            return;
        }
        if let Some((car, _, _)) = self.amb_cars.remove(&e.key) {
            car.remove();
            self.amb_gone += 1;
        }
        if let Some((car, _, _)) = self.amb_parked.remove(&e.key) {
            car.remove();
            self.park_gone += 1;
        }
        KEY_REUSED.fetch_add(1, Relaxed);
    }

    /// A101 receiver: the host's parked cars. For each one, use our own car if the same model stands within
    /// 2.5 m, else make one there; gone 5 s after the host stops sending it (ours: just forgotten).
    fn ambient_parked_tick(&mut self, active: bool, incoming: Vec<revived_proto::AmbientEntity>, now: Instant) {
        if active {
            let mine = unsafe { engine::ped_vehicle(engine::local_ped()) };
            for e in incoming {
                self.drop_reused_key(&e);
                if let Some(slot) = self.amb_cars.get_mut(&e.key) {
                    slot.1 = e; // traffic that parked: the traffic copy stays and settles there
                    slot.2 = now;
                    continue;
                }
                if let Some(slot) = self.amb_parked.get_mut(&e.key) {
                    slot.1 = e;
                    slot.2 = now;
                    continue;
                }
                if self.amb_parked.len() >= 140 {
                    continue;
                }
                let at = Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32);
                // A car a player drives or left here (theirs on the host is "just a parked car" to the host's
                // scan): it already stands here, never a second one inside it (c93-13: game 2 went down
                // seconds after the host player stepped out of their car).
                let players_car = self
                    .cars
                    .values()
                    .map(|c| c.ptr)
                    .chain(self.parked.iter().map(|c| c.ptr))
                    .chain(self.local_cars.iter().copied().filter(|c| engine::Pool::Vehicles.slot_of(*c).is_some()))
                    .chain(mine)
                    .any(|c| unsafe { engine::position(c) }.distance(at) < 5.0);
                if players_car {
                    continue;
                }
                let ours: Vec<usize> = self
                    .cars
                    .values()
                    .map(|c| c.ptr)
                    .chain(self.parked.iter().map(|c| c.ptr))
                    .chain(self.test_cars.iter().map(|c| c.ptr))
                    .chain(self.amb_cars.values().map(|(c, _, _)| c.ptr))
                    .chain(self.amb_parked.values().map(|(c, _, _)| c.ptr))
                    .chain(mine)
                    .collect();
                let same = engine::Pool::Vehicles
                    .live()
                    .into_iter()
                    .filter(|c| !ours.contains(c) && unsafe { engine::model_of(*c) } as u32 == e.model)
                    .map(|c| (unsafe { engine::position(c) }.distance(at), c))
                    .filter(|(d, _)| *d < 2.5)
                    .min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((_, ptr)) = same {
                    let car = Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: None, finished: false, ptr, model: e.model, params: None, born: now, awake: true, seated: false, adopted: true, started: false, last_heading: None };
                    self.amb_parked.insert(e.key, (car, e, now));
                    self.park_adopted += 1;
                    continue;
                }
                // One new car per 250 ms at most, and never inside a player or a body.
                if self.park_made_last.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
                    continue;
                }
                let on_someone = std::iter::once(engine::local_ped())
                    .chain(self.actors.values().map(|a| a.ptr))
                    .any(|p| unsafe { engine::position(p) }.distance(at) < 4.0);
                if on_someone {
                    continue;
                }
                let req_id = 200 + (e.key % 50) as u8;
                let Some(model_id) = self.models.vehicle(e.model, req_id, at) else { continue };
                if let Some((ptr, params)) = veh_room().then(|| engine::create_vehicle(model_id, at, quat_heading(e.rot))).flatten() {
                    let awake = unsafe { engine::add_entity_to_world_and_wake(ptr) };
                    self.models.done(req_id);
                    let car = Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: None, finished: false, ptr, model: e.model, params, born: now, awake, seated: false, adopted: false, started: false, last_heading: None };
                    self.amb_parked.insert(e.key, (car, e, now));
                    self.park_made += 1;
                    self.park_made_last = Some(now);
                }
            }
        }
        let stale: Vec<u16> = self
            .amb_parked
            .iter()
            .filter(|(_, (c, _, seen))| !c.live() || (c.old_enough() && (!active || seen.elapsed() > Duration::from_secs(9))))
            .map(|(k, _)| *k)
            .collect();
        for k in stale {
            if let Some((car, _, _)) = self.amb_parked.remove(&k) {
                car.remove();
                self.park_gone += 1;
            }
        }
        for (car, _, _) in self.amb_parked.values_mut() {
            car.params_cleanup();
            if !car.awake && car.settled.is_some() {
                car.awake = unsafe { engine::add_entity_to_world_and_wake(car.ptr) };
            }
        }
    }

    /// A101 receiver: delete up to `max` of our own parked cars that the host doesn't have, inside the
    /// area the host's parked list covers around us (so both games end up with the same parked cars).
    fn clear_local_parked(&mut self, local: usize, max: usize) {
        if !ambient_parked_on() || self.amb_parked.len() < 4 {
            return;
        }
        if self.park_clear_last.is_some_and(|t| t.elapsed() < Duration::from_millis(400)) {
            return;
        }
        self.park_clear_last = Some(Instant::now());
        let me = unsafe { engine::position(local) };
        let others: Vec<Vec3> = DESIRED.lock().map(|d| d.iter().map(|p| p.at).collect()).unwrap_or_default();
        let entries: Vec<(Vec3, u32)> =
            self.amb_parked.values().map(|(_, e, _)| (Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32), e.model)).collect();
        // Covered: as far as the furthest host entry that is nearer to us than to any other player.
        let cover = entries
            .iter()
            .filter(|(at, _)| others.iter().all(|o| o.distance(*at) >= me.distance(*at)))
            .map(|(at, _)| me.distance(*at))
            .fold(0.0f32, f32::max)
            .min(90.0)
            - 3.0;
        let mine = unsafe { engine::ped_vehicle(local) };
        let ours: Vec<usize> = self
            .cars
            .values()
            .map(|c| c.ptr)
            .chain(self.parked.iter().map(|c| c.ptr))
            .chain(self.test_cars.iter().map(|c| c.ptr))
            .chain(self.amb_cars.values().map(|(c, _, _)| c.ptr))
            .chain(self.amb_parked.values().map(|(c, _, _)| c.ptr))
            .chain(self.local_cars.iter().copied())
            .chain(mine)
            .collect();
        let peds = engine::Pool::Peds.live();
        let mut done = 0;
        for car in engine::Pool::Vehicles.live() {
            if done >= max || ours.contains(&car) {
                continue;
            }
            let at = unsafe { engine::position(car) };
            if at.distance(me) > cover {
                continue;
            }
            let v = unsafe { engine::velocity(car) }.unwrap_or(Vec3::new(0.0, 0.0, 0.0));
            if v.x * v.x + v.y * v.y + v.z * v.z >= 0.25 || peds.iter().any(|p| unsafe { engine::ped_vehicle(*p) } == Some(car)) {
                continue;
            }
            let model = unsafe { engine::model_of(car) } as u32;
            if entries.iter().any(|(p, m)| *m == model && p.distance(at) < 2.5) {
                continue; // the host has this one: it gets used as the copy
            }
            unsafe { engine::delete_vehicle(car) };
            done += 1;
            self.park_cleared += 1;
        }
    }

    /// A80 receiver, vehicles: spawn a car for each relayed traffic entry (at most 24), steer it to the
    /// host's transform with the host's velocity (as A70's drive_car), and remove it ~1.5 s after the
    /// host stops sending it. Only while another player hosts (or the echo test runs).
    fn ambient_cars_tick(&mut self, suppress: bool) {
        use revived_proto::AmbientKind;
        let mut incoming: Vec<revived_proto::AmbientEntity> = AMBIENT_IN.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
        // A114: a vehicle's preset rides in the two quaternion slots a yaw never uses; taken out here so the
        // rest sees a plain yaw quaternion.
        for e in incoming.iter_mut().filter(|e| e.kind == AmbientKind::Vehicle) {
            let preset = veh_preset_unpack(e);
            if preset != 0 {
                self.veh_preset_want.insert(e.key, preset);
            }
        }
        let active = (suppress || self.test_ambient_echo) && !TEST_AMBIENT_OFF.load(Relaxed);
        if active && ambient_peds_on() {
            self.amb_ped_in.extend(incoming.iter().filter(|e| e.kind == AmbientKind::Ped).copied());
        }
        let now = Instant::now();
        let (parked_in, incoming): (Vec<_>, Vec<_>) =
            incoming.into_iter().filter(|e| e.kind == AmbientKind::Vehicle).partition(|e| e.flags & AMB_PARKED != 0 && ambient_parked_on());
        crumb("parked-tick");
        let parts_off = TEST_AMB_PARTS_OFF.load(Relaxed);
        self.ambient_parked_tick(active && parts_off & 1 == 0, parked_in, now);
        crumb("traffic-copies");
        if active && parts_off & 2 == 0 {
            for e in incoming.into_iter() {
                self.drop_reused_key(&e);
                if let Some(slot) = self.amb_cars.get_mut(&e.key) {
                    slot.1 = e;
                    slot.2 = now;
                    continue;
                }
                // A parked copy that drove off: it's traffic now, same car.
                if let Some((car, _, _)) = self.amb_parked.remove(&e.key) {
                    self.amb_cars.insert(e.key, (car, e, now));
                    continue;
                }
                if self.amb_cars.len() >= TEST_AMB_CAP.load(Relaxed) as usize {
                    continue;
                }
                let at = Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32);
                // c93-18: a car a player left here is "just a car" to the host's scan, and once it was nudged
                // it came over as traffic and got a second copy on top. Same rule as for parked copies.
                let players_car = self
                    .cars
                    .values()
                    .map(|c| c.ptr)
                    .chain(self.parked.iter().map(|c| c.ptr))
                    .chain(self.local_cars.iter().copied().filter(|c| engine::Pool::Vehicles.slot_of(*c).is_some()))
                    .any(|c| unsafe { engine::position(c) }.distance(at) < 5.0);
                if players_car {
                    continue;
                }
                // A118: just after we stopped hosting, our own vehicle that this one is becomes the copy.
                if self.claim_until.is_some_and(|t| now < t) {
                    if let Some(car) = self.claim_car(e.model, at, now) {
                        self.amb_cars.insert(e.key, (car, e, now));
                        CARS_CLAIMED.fetch_add(1, Relaxed);
                        continue;
                    }
                }
                let from_me = at.distance(unsafe { engine::position(engine::local_ped()) });
                if from_me > TEST_AMB_RADIUS.load(Relaxed) as f32 || from_me < 4.0 {
                    continue; // too far, or it would be made on top of the local player
                }
                // c93-19: 19 copies made and 11 removed in 4 s at a busy road, then the title's main thread
                // stopped. One new traffic copy per 300 ms at most.
                if self.amb_made_last.is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
                    continue;
                }
                let req_id = 200 + (e.key % 50) as u8;
                let Some(model_id) = self.models.vehicle(e.model, req_id, at) else { continue };
                if let Some((ptr, params)) = veh_room().then(|| engine::create_vehicle(model_id, at, quat_heading(e.rot))).flatten() {
                    let awake = unsafe { engine::add_entity_to_world_and_wake(ptr) };
                    self.models.done(req_id);
                    let car = Car { slot: engine::Pool::Vehicles.slot_of(ptr), settled: None, finished: false, ptr, model: e.model, params, born: now, awake, seated: false, adopted: false, started: false, last_heading: None };
                    if amb_mission() {
                        if let Some(n) = self.native(N_SET_ENTITY_AS_MISSION_ENTITY) {
                            unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(ptr))).bool(true).bool(true), 0) };
                            MISSION_MARKED.fetch_add(1, Relaxed);
                        }
                    }
                    self.amb_cars.insert(e.key, (car, e, now));
                    self.amb_made += 1;
                    self.amb_made_last = Some(now);
                }
            }
        }
        // Gone: not relayed for 1.5 s, removed by the game, or ambient sync no longer applies here.
        let stale: Vec<u16> = self
            .amb_cars
            .iter()
            .filter(|(_, (c, _, seen))| !c.live() || (c.old_enough() && (!active || parts_off & 2 != 0 || seen.elapsed() > Duration::from_millis(3000))))
            .map(|(k, _)| *k)
            .collect();
        for k in stale {
            if let Some((car, _, _)) = self.amb_cars.remove(&k) {
                car.remove();
                self.amb_gone += 1;
            }
        }
        let n_spin = self.native(N_SET_ENTITY_ANGULAR_VELOCITY);
        let mut err_max = self.amb_err_max;
        let no_steer = parts_off & 8 != 0;
        let no_spin = parts_off & 16 != 0;
        // A111: the local player on foot (alive). A traffic copy only follows the host's car; it does not see
        // the player in its way (c93-39: with the test's own repositioning off, player 2 was moved 21 m in
        // one 10 s span and 1-8 m in most others while standing by the road).
        let me_foot = {
            let local = engine::local_ped();
            let ok = engine::Pool::Peds.slot_of(local).is_some() && unsafe { engine::ped_vehicle(local).is_none() && engine::death_state(local) < g::death_state::DYING };
            ok.then(|| unsafe { engine::position(local) })
        };
        for (car, e, _) in self.amb_cars.values_mut() {
            car.params_cleanup();
            if no_steer {
                continue;
            }
            unsafe {
                if car.settled.is_none() && !car.adopted {
                    continue; // not steered, moved or added before the world entity manager is done with it
                }
                if !car.awake {
                    car.awake = engine::add_entity_to_world_and_wake(car.ptr);
                    if !car.awake && car.born.elapsed() < Duration::from_secs(3) {
                        continue;
                    }
                }
                let at = Vec3::new(e.pos[0] as f32, e.pos[1] as f32, e.pos[2] as f32);
                let heading = quat_heading(e.rot);
                let cur = engine::position(car.ptr);
                let err = cur.distance(at);
                err_max = err_max.max(err);
                // The local player stands in its way (within its next 1.2 s of travel plus 4 m, under 1.9 m to
                // the side), touches it, or stands where it would be put: the copy holds still instead of
                // driving or being placed into the player. It catches up or is re-placed once the way is clear.
                if let Some(me) = me_foot {
                    let (vx, vy) = (e.vel[0], e.vel[1]);
                    let speed = vx.hypot(vy);
                    let (dx, dy) = (me.x - cur.x, me.y - cur.y);
                    let near = dx.hypot(dy);
                    let level = (me.z - cur.z).abs() < 2.5;
                    let ahead = speed > 0.5 && {
                        let along = (dx * vx + dy * vy) / speed;
                        let side = (dx * vy - dy * vx).abs() / speed;
                        along > 0.0 && along < speed * 1.2 + 4.0 && side < 1.9
                    };
                    if level && (near < 2.6 || ahead || at.distance(me) < 3.0) {
                        let v = engine::velocity(car.ptr).unwrap_or(Vec3::new(0.0, 0.0, 0.0));
                        engine::set_velocity(car.ptr, Vec3::new(0.0, 0.0, v.z.min(0.0)));
                        AMB_YIELDS.fetch_add(1, Relaxed);
                        continue;
                    }
                }
                // Far off, or under/over the host's spot by more than 3 m (it hit something): warp, rather than
                // ramming it there at speed (tester, 2026-12-07: "cars flying everywhere through buildings").
                if err > 12.0 || (at.z - cur.z).abs() > 3.0 {
                    engine::set_entity_position(car.ptr, at, true);
                    engine::set_entity_heading(car.ptr, heading);
                    engine::set_velocity(car.ptr, Vec3::new(e.vel[0], e.vel[1], 0.0));
                    self.amb_warps += 1;
                    continue;
                }
                let (cx, cy) = (((at.x - cur.x) * 2.0).clamp(-6.0, 6.0), ((at.y - cur.y) * 2.0).clamp(-6.0, 6.0));
                engine::set_velocity(car.ptr, Vec3::new(e.vel[0] + cx, e.vel[1] + cy, e.vel[2] + (at.z - cur.z).clamp(-2.0, 2.0)));
                let mut herr = heading - engine::heading(car.ptr);
                while herr > std::f32::consts::PI { herr -= std::f32::consts::TAU; }
                while herr < -std::f32::consts::PI { herr += std::f32::consts::TAU; }
                match n_spin {
                    Some(f) if herr.abs() < 0.6 && !no_spin => {
                        cmd::invoke(f, Args::new().handle(Handle(engine::script_handle(car.ptr))).vec3(Vec3::new(0.0, 0.0, (herr * 4.0).clamp(-4.0, 4.0))), 0);
                    }
                    _ if no_spin && herr.abs() < 0.3 => {}
                    _ => {
                        engine::set_entity_heading(car.ptr, heading);
                    }
                }
            }
        }
        self.amb_err_max = err_max;
    }
}

pub fn report() -> String {
    // A106: our tick has not run since the last status line (5 s apart): the title's main thread has stopped.
    // Sample where every thread is, on the 2nd and 4th line in a row (10 s and 20 s in).
    let stall = {
        static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
        static QUIET: AtomicU32 = AtomicU32::new(0);
        let calls = CALLS.load(Relaxed) as u64;
        if LAST.swap(calls, Relaxed) == calls && calls > 0 {
            let q = QUIET.fetch_add(1, Relaxed) + 1;
            if q == 2 || q == 4 { format!(" STALL[{q}] {} {}", world_tables_line(), stall::sample(HOME.load(Relaxed) as u32)) } else { format!(" STALL[{q}] {}", world_tables_line()) }
        } else {
            QUIET.store(0, Relaxed);
            format!(" {}", world_tables_line())
        }
    };
    let Some(mut w) = WORLD.get().and_then(|m| m.try_lock().ok()) else {
        return format!("dedicated: busy{stall}");
    };
    let dressed = w.actors.values().filter(|a| a.dressed).count();
    let (err_max, snaps) = (std::mem::take(&mut w.car_err_max), std::mem::take(&mut w.heading_snaps));
    let amb_err = std::mem::take(&mut w.amb_err_max);
    let blips = w.blips.report();
    format!("dedicated: home={} calls={} ticks={} skip_thread={} skip_world={} skip_desired={} bodies={} created={} dressed={} drives={} removed={} tags={} shown={} alerts={} freed={} max_travel={:.2}m deaths={} respawns={} remote_models={} local_model={:#x} weapons_drawn={} weapons_unknown={} shots_sent={} shots_played={} shots_bullet={} aim_faced={} shots_fired_real={} remote_ammo={} car_err_max={:.2}m heading_snaps={} local_weapon={:#x} cars={} cars_made={} cars_adopted={} passenger_cars_dropped={} passengers_shared={} seated={} unseated={} seat_attempts={} exits={} exits_clean={} parked={} car_warps={} fallback={:?} near=[{}] [{}] own_outfits={} local_outfit={} death_state={:?} life={:#06x} time_kept={} time_blocked={} dead_ticks={} dead_secs={:.1} dead_scale_min={:.2} viewport={:?} deaths_announced={} last_death={:?} hits_sent={} hits_ignored={} hits_taken={} damage_taken={} ambient_reports={} ambient_reported={} ambient=[{}] suppress_ticks={} traffic_cleared={} walkers_cleared={} amb_cars={} amb_peds={} amb_drivers={} drivers=[{}] amb_peds_made={} amb_dressed={} amb_outfits_sent={} amb_outfits=[{}] amb_made={} amb_gone={} amb_warps={} amb_err_max={:.1}m {} {}",
        HOME.load(Relaxed), CALLS.load(Relaxed), TICKS.load(Relaxed), SKIP_THREAD.load(Relaxed), SKIP_WORLD.load(Relaxed), SKIP_DESIRED.load(Relaxed), w.actors.len(), w.created, dressed, w.drives, w.removed, w.tags, w.labels.len(), w.alerts_shown, w.retired, w.furthest, w.deaths, w.respawns, w.remote_models, super::LOCAL_MODEL.load(Relaxed), w.weapons_drawn, w.weapons_unknown, w.shots_sent, w.shots_played, w.shots_bullet, w.aim_faced, w.shots_fired_real, w.gunner_ammo, err_max, snaps, super::LOCAL_WEAPON.load(Relaxed) & 0x1_ffff_ffff, w.cars.len(), w.cars_made, w.cars_adopted, PASSENGER_CARS_DROPPED.load(Relaxed), PASSENGERS_SHARED.load(Relaxed), w.seated, w.unseated, w.seat_attempts, w.exits, w.exits_clean, w.parked.len(), w.car_warps, w.models.fallback_name, w.near_cars, w.car_probe, w.own_outfits, super::LOCAL_OUTFIT.lock().map_or(0, |o| o.len()), w.last_death_state, super::LOCAL_LIFE.load(Relaxed), w.time_kept, w.time_blocked, w.dead_ticks, w.dead_secs, w.dead_scale_min, w.extent, w.deaths_announced, w.last_death_msg, w.hits_sent, w.hits_ignored, w.hits_taken, w.damage_taken, w.ambient_reports, w.ambient_reported, w.ambient_seen, w.suppress_ticks, w.traffic_cleared, w.walkers_cleared, w.amb_cars.len(), w.amb_peds.len(), w.amb_drivers, w.amb_driver_note, w.amb_peds_made, w.amb_outfits_dressed, w.amb_outfit_sent.len(), w.amb_outfit_note, w.amb_made, w.amb_gone, w.amb_warps, amb_err, w.detail, WEAPON_NOTE.lock().map(|n| n.clone()).unwrap_or_default()) + &format!(
            " shadows_made={} shadows_back={} shadows_now={} shadows_strayed={} rob_asked={} confronts={} rogue_copies={} threats_sent={} threats_in={} threats_applied={} threats_no_body={} threats_already={} slowmo_reset={} slowmo_min={:.3} own_hidden={} key_reused={} walkers_undeletable={} undeletable_now={} staff_claimed={} staff_hidden={} hidden_now={} car_rest_ticks={} car_blocked_ticks={} passenger_seat_moved={} passenger_no_seat={} passenger_last=[{}]",
            SHADOWS_MADE.load(Relaxed),
            SHADOWS_BACK.load(Relaxed),
            w.shadow.len(),
            SHADOWS_STRAYED.load(Relaxed),
            ROB_ASKED.load(Relaxed),
            NPC_CONFRONTS.load(Relaxed),
            ROGUE_COPIES.load(Relaxed),
            NPC_THREATS_SENT.load(Relaxed),
            NPC_THREATS_IN.load(Relaxed),
            NPC_THREATS_APPLIED.load(Relaxed),
            NPC_THREATS_NO_BODY.load(Relaxed),
            NPC_THREATS_ALREADY.load(Relaxed),
            SLOWMO_RESET.load(Relaxed),
            SLOWMO_MIN.load(Relaxed) as f32 / 1000.0,
            OWN_HIDDEN.load(Relaxed),
            KEY_REUSED.load(Relaxed),
            WALKERS_UNDELETABLE.load(Relaxed),
            w.undeletable.len(),
            STAFF_CLAIMED.load(Relaxed),
            STAFF_HIDDEN.load(Relaxed),
            w.staff_hidden.len(),
            CAR_REST_TICKS.load(Relaxed),
            CAR_BLOCKED_TICKS.load(Relaxed),
            PASSENGER_SEAT_MOVED.load(Relaxed),
            PASSENGER_NO_SEAT.load(Relaxed),
            PASSENGER_LAST.lock().map(|s| s.clone()).unwrap_or_default()
        ) + " crumb=" + &CRUMB.lock().map(|c| c.clone()).unwrap_or_default() + &stall + " " + &blips + &w.paint.report()
}

/// A85: round-trip time to the server in ms (u32::MAX = unknown) and our player id (0 = none),
/// set by the core every tick with [`set_session`].
static RTT_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static LOCAL_ID: AtomicU32 = AtomicU32::new(0);

/// Lets the top bar show the ping and who the host is. Meant to be called from the core's tick
/// (`client/src/core/entry.rs`, next to `publish`); until then the bar shows only the player count.
#[allow(dead_code)]
pub fn set_session(rtt_us: Option<u64>, player_id: Option<u8>) {
    RTT_MS.store(rtt_us.map_or(u32::MAX, |r| ((r + 500) / 1000).min(9999) as u32), Relaxed);
    LOCAL_ID.store(player_id.map_or(0, u32::from), Relaxed);
}

/// The top bar's texts: host, players, ping, area, and "1" when the area is ours (empty parts are left
/// out). Empty players = hidden.
///
/// The protocol has no host flag yet, so "host" is the player with the lowest id still in the
/// session: whoever joined first, which on a LAN is the one who started the server.
fn session_bar(peers: &[Peer]) -> [String; 5] {
    if peers.is_empty() {
        return Default::default();
    }
    // Without our own id (set_session not called yet) the host can't be told: leave it out.
    let me = LOCAL_ID.load(Relaxed);
    let host = match peers.iter().min_by_key(|p| p.id) {
        _ if me == 0 => String::new(),
        Some(p) if u32::from(p.id) < me => p.name.clone(),
        _ => "You".into(),
    };
    let rtt = RTT_MS.load(Relaxed);
    // A118: whose game supplies the traffic and pedestrians where we are (the server's AmbientHost for us):
    // our own ("Your area", green disc) or another player's ("<name>'s area", blue ring). Nothing while
    // world sync is off or no host is in reach.
    let area = AMBIENT_HOST.load(Relaxed);
    let (area_text, mine) = match (area & 0xff, area & 0x100 != 0) {
        (0, _) => (String::new(), false),
        (_, true) => ("Your area".to_string(), true),
        (id, false) => (peers.iter().find(|p| u32::from(p.id) == id).map_or(format!("#{id}'s area"), |p| format!("{}'s area", p.name)), false),
    };
    [host, format!("{}/16", peers.len() + 1), if rtt == u32::MAX { String::new() } else { format!("{rtt} ms") }, area_text, if mine { "1".into() } else { "0".into() }]
}

/// Hide tags (but keep edge markers) further than this, metres.
const MAX_TAG_DIST: f32 = 500.0;
/// Edge markers sit this far inside the picture, as a fraction of its size.
const EDGE_INSET: [f32; 2] = [0.045, 0.07];

/// Where and how one player's marker is drawn, in normalised screen units.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mark {
    /// 0 = hidden, 1 = tag over the head, 2 = edge marker.
    mode: i32,
    at: [f32; 2],
    /// Edge arrow direction, degrees (0 = right, 90 = down).
    angle: f32,
    scale: f32,
    alpha: f32,
}

impl Mark {
    const HIDE: Mark = Mark { mode: 0, at: [0.0; 2], angle: 0.0, scale: 1.0, alpha: 1.0 };
}

fn dist_text(d: f32) -> String {
    if !d.is_finite() {
        String::new()
    } else if d < 1000.0 {
        format!("{d:.0} m")
    } else {
        format!("{:.1} km", d / 1000.0)
    }
}

/// The A67 layout, for the in-game movie: a tag over the head when on screen, else a marker on
/// the nearest edge (behind the camera: along the bottom, on the player's side).
fn mark(p: &Peer) -> Option<Mark> {
    let d = p.dist;
    // Near players full size, far ones down to 60%; fade past 150 m.
    let scale = if d.is_finite() { (1.1 - d / 200.0).clamp(0.6, 1.0) } else { 1.0 };
    let alpha = if d.is_finite() { (1.0 - (d - 150.0).max(0.0) / 350.0).clamp(0.55, 1.0) } else { 1.0 };
    let (lo, hi) = (EDGE_INSET, [1.0 - EDGE_INSET[0], 1.0 - EDGE_INSET[1]]);
    match (p.tag, p.behind_x) {
        (Some([x, y]), _) if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) => {
            if d.is_finite() && d > MAX_TAG_DIST {
                return None;
            }
            Some(Mark { mode: 1, at: [x, y], angle: 0.0, scale, alpha: if p.dead || p.lost { alpha * 0.5 } else { alpha } })
        }
        (Some([x, y]), _) => {
            // In front but off the picture: on the edge along the line from the centre (16:9).
            let (cx, cy) = (x - 0.5, (y - 0.5) * 9.0 / 16.0);
            let t = 0.5 / (x - 0.5).abs().max((y - 0.5).abs()).max(1e-6);
            let at = [(0.5 + (x - 0.5) * t).clamp(lo[0], hi[0]), (0.5 + (y - 0.5) * t).clamp(lo[1], hi[1])];
            Some(Mark { mode: 2, at, angle: cy.atan2(cx).to_degrees(), scale: 0.85, alpha: 1.0 })
        }
        (None, Some(bx)) => {
            Some(Mark { mode: 2, at: [bx.clamp(lo[0], hi[0]), hi[1]], angle: 90.0, scale: 0.85, alpha: 1.0 })
        }
        (None, None) => None,
    }
}

fn tag_args<'a>(id: u8, name: &'a str, dist: &'a str, mk: &Mark, extent: [f32; 2], depth: f32) -> [Arg<'a>; 11] {
    [
        Arg::Int(id as i32),
        Arg::Str(name),
        Arg::Str(dist),
        Arg::Num((mk.at[0] * extent[0]) as f64),
        Arg::Num((mk.at[1] * extent[1]) as f64),
        Arg::Int(mk.mode),
        Arg::Num(mk.angle as f64),
        Arg::Num(mk.scale as f64),
        Arg::Num(mk.alpha as f64),
        // Nearer = larger depth = drawn on top.
        Arg::Num(if depth.is_finite() { depth as f64 } else { 0.0 }),
        // A85: the player's colour (tag icon, name, edge arrow), the same as in the session bar.
        Arg::Int(super::blips::tint(id) as i32),
    ]
}

/// Rough on-screen size of a tag pill, normalised (16:9, 1.0 = picture width/height), for overlap.
fn pill_size(name: &str, dist: &str, scale: f32) -> [f32; 2] {
    let chars = (name.chars().count() + dist.chars().count() + 1) as f32;
    // A85 slim chip: icon, name and distance on one line.
    [(chars * 0.0052 + 0.022) * scale, 0.028 * scale]
}

/// Stacks overlapping tags: the nearest player keeps its place, others move up just enough to
/// clear the ones already placed. Edge markers are spread the same way along their edge.
fn declutter(marks: &mut [(u8, Mark)], peers: &[Peer]) {
    let info = |id: u8| peers.iter().find(|p| p.id == id).map(|p| (p.dist, p.name.as_str()));
    let mut order: Vec<usize> = (0..marks.len()).collect();
    order.sort_by(|a, b| {
        let da = info(marks[*a].0).map_or(f32::MAX, |i| if i.0.is_finite() { i.0 } else { f32::MAX });
        let db = info(marks[*b].0).map_or(f32::MAX, |i| if i.0.is_finite() { i.0 } else { f32::MAX });
        da.total_cmp(&db)
    });
    let mut placed: Vec<(i32, [f32; 2], [f32; 2])> = Vec::new();
    for i in order {
        let (id, mk) = marks[i];
        let (dist, name) = info(id).unwrap_or((f32::NAN, ""));
        let size = pill_size(name, &dist_text(dist), mk.scale);
        let mut at = mk.at;
        // Up for tags (they hang above heads), sideways-up for edge markers.
        for _ in 0..8 {
            let hit = placed.iter().find(|(mode, p, s)| {
                *mode == mk.mode
                    && (at[0] - p[0]).abs() < (size[0] + s[0]) / 2.0
                    && (at[1] - p[1]).abs() < (size[1] + s[1]) / 2.0
            });
            match hit {
                Some((_, p, s)) => at[1] = p[1] - (size[1] + s[1]) / 2.0 - 0.004,
                None => break,
            }
        }
        marks[i].1.at = at;
        placed.push((mk.mode, at, size));
    }
}

/// `CPed::SetHealth(ped, health, 1)`, as VIper's `heal` calls it; 0 kills the ped the game's way.
///
/// # Safety
/// `ped` must be a live `CPed` (not the player); `PED_SET_HEALTH` validated in [`install`].
unsafe fn set_health(ped: usize, health: f32) {
    // The flag is read as a whole 32-bit register (`mov ebx, r8d`): passed as u32 so its upper bits are zero
    // (c93-37: it arrived as 0x501).
    let f = core::mem::transmute::<usize, extern "C" fn(usize, f32, u32)>(viper_rt::link::game_addr(
        g::PED_SET_HEALTH.rva,
    ));
    f(ped, health, 1);
}

/// The game's time scale as `TIME_SCALE_SET` stores it: that function ends its fast path with
/// `vmovss [rip+disp32], xmm0` (`c5 fa 11 05`) at +0x13, so the variable is found from its own code.
fn time_scale_now() -> Option<f32> {
    let f = super::mem::base() + g::TIME_SCALE_SET.rva as usize;
    let mut code = [0u8; 8];
    if !super::mem::read_into(f + 0x13, &mut code) || code[..4] != [0xc5, 0xfa, 0x11, 0x05] {
        return None;
    }
    let disp = i32::from_le_bytes([code[4], code[5], code[6], code[7]]) as isize;
    let addr = (f as isize + 0x13 + 8 + disp) as usize;
    let mut v = [0u8; 4];
    super::mem::read_into(addr, &mut v).then(|| f32::from_le_bytes(v))
}

/// Remote players' models (A77): the protocol carries the low 32 bits of the 64-bit model hash, so
/// they're matched against the game's own ped models once; models are streamed in on request.
#[derive(Default)]
struct Models {
    /// low 32 bits -> full hash, for every ped model the game defines (built on first use).
    peds: Option<std::collections::HashMap<u32, u64>>,
    /// Per remote player: (request word, first asked).
    pending: BTreeMap<u8, (u16, Instant)>,
    /// low 32 bits -> full hash, for every vehicle model (A70).
    vehicles: Option<std::collections::HashMap<u32, u64>>,
    /// Name of the last fallback vehicle model (A70 diagnostics).
    fallback_name: String,
}

impl Models {
    fn resolve(&mut self, low: u32) -> Option<u64> {
        if low == 0 {
            return None;
        }
        let peds = self.peds.get_or_insert_with(|| {
            engine::all_models()
                .into_iter()
                .filter(|(_, kind)| *kind == g::archetype::TYPE_PED)
                .map(|(h, _)| (h as u32, h))
                .collect()
        });
        peds.get(&low).copied()
    }
    /// A70: a loaded vehicle model id for `low` (asks for it while it streams); if `low` is unknown,
    /// any vehicle model already in memory.
    fn vehicle(&mut self, low: u32, id: u8, at: Vec3) -> Option<u32> {
        let vehs = self.vehicles.get_or_insert_with(|| {
            engine::vehicle_models().into_iter().map(|m| (m.hash as u32, m.hash)).collect()
        });
        if let Some(info) = vehs.get(&low).and_then(|h| engine::lookup_model(*h)) {
            if engine::model_loaded(info.id) {
                return Some(info.id);
            }
            let asked = self.pending.entry(id).or_insert_with(|| (engine::request_model(info.id), Instant::now()));
            if asked.1.elapsed() < Duration::from_secs(10) {
                return None;
            }
        }
        // Unknown or never streamed: the model of the nearest real road vehicle to where it's needed
        // (a parked or passing car is loaded by definition). Not planes/helicopters/blimps (larp types
        // 1/5/6). "Any loaded model" picked a jet ski in a70-04.
        let local = engine::local_ped();
        let mine = unsafe { engine::ped_vehicle(local) };
        let near = engine::Pool::Vehicles
            .live()
            .into_iter()
            .filter(|v| Some(*v) != mine)
            .filter(|v| !matches!(super::vehicle::veh_type(*v), Some(1 | 5 | 6)))
            .map(|v| (unsafe { engine::position(v) }.distance(at), v))
            .filter(|(d, _)| *d < 150.0)
            .min_by(|a, b| a.0.total_cmp(&b.0))?;
        let hash = unsafe { engine::model_of(near.1) };
        self.fallback_name = engine::vehicle_models()
            .into_iter()
            .find(|m| m.hash == hash)
            .and_then(|m| engine::text(m.name_label))
            .unwrap_or_else(|| format!("{hash:#x}"));
        engine::lookup_model(hash).map(|i| i.id).filter(|id| engine::model_loaded(*id))
    }
    /// The full hash once its model is in memory; asks for it (once) otherwise.
    fn ready(&mut self, hash: u64, id: u8) -> Option<u64> {
        let info = engine::lookup_model(hash).filter(|m| m.kind == g::archetype::TYPE_PED)?;
        if engine::model_loaded(info.id) {
            return Some(hash);
        }
        self.pending.entry(id).or_insert_with(|| (engine::request_model(info.id), Instant::now()));
        None
    }
    /// Starts (once) the wait clock for player `id` without a model request.
    fn wait(&mut self, id: u8) {
        self.pending.entry(id).or_insert((0, Instant::now()));
    }
    fn waited(&self, id: u8) -> Duration {
        self.pending.get(&id).map_or(Duration::ZERO, |(_, t)| t.elapsed())
    }
    /// The body exists: its ped keeps the model; drop our request.
    fn done(&mut self, id: u8) {
        if let Some((word, _)) = self.pending.remove(&id) {
            if word != 0 {
                engine::release_model_request(word);
            }
        }
    }
}

/// A remote player's vehicle (A70).
struct Car {
    /// Pool slot and generation when the record was made.
    slot: Option<u32>,
    /// When the world entity manager was first seen to be done registering it (see `Car::settle`).
    settled: Option<Instant>,
    /// The title's finishing step for a new vehicle was done by us (see `veh_finish`).
    finished: bool,
    ptr: usize,
    model: u32,
    params: Option<Box<engine::VehicleParams>>,
    born: Instant,
    /// Its physics joined the world (add_entity_to_world_and_wake took).
    awake: bool,
    /// The body is in it (as the game reports).
    seated: bool,
    /// A car that already existed here (not spawned by us): never deleted by us.
    adopted: bool,
    /// Engine started / handbrake released (A70).
    started: bool,
    /// The network heading last tick, for their turn rate.
    last_heading: Option<(f32, Instant)>,
}

impl Car {
    /// Still the very vehicle this record was made for (slot and generation), not a later one at the
    /// same address: the title removes and makes vehicles all the time at a busy road.
    fn live(&self) -> bool {
        self.slot.is_some() && engine::Pool::Vehicles.slot_of(self.ptr) == self.slot
    }
    /// c93-21: a copy must not be deleted while the world is still setting it up from its create params
    /// (`KEEP_MS`): at a busy road copies came and went within 1.5-3 s and the title's main thread stopped,
    /// even with the copies standing still. Cars we did not make are never deleted by us, so they pass.
    fn old_enough(&self) -> bool {
        self.adopted || (self.settled_for(2000) && self.born.elapsed() >= Duration::from_millis(g::vehicle_params::KEEP_MS + 2000))
    }
    /// c93-33: at the busy-road freeze the title's main thread waits for the world entity manager's async
    /// work while worker jobs wait for the manager's lock. The manager keeps a pointer to a new vehicle's
    /// create params "until it has processed the new entity"; we freed them after a fixed 3.5 s, steered,
    /// re-added and deleted cars whether or not it was done. Now nothing touches a car we made until the
    /// manager no longer lists it as pending (the title's own check) and its physics instance is attached.
    fn settle(&mut self) -> bool {
        if self.adopted {
            return true;
        }
        if self.settled.is_none() && self.live() {
            // SAFETY: a live vehicle; the check is the one the title's update scheduler uses.
            let phys = unsafe { super::mem::read::<usize>(self.ptr + g::entity::PHYSICS_INST) != 0 };
            if phys && !self.finished && self.born.elapsed() >= Duration::from_millis(150) {
                // The world entity manager has processed the registration (physics attached): now the
                // step the title's own spawner runs next, which takes the vehicle off the pending set.
                let params = self.params.as_deref().map(|p| p as *const engine::VehicleParams as usize);
                unsafe { veh_finish(self.ptr, params) };
                self.finished = true;
            }
            let done = phys && unsafe { !world_pending(self.ptr) };
            if done {
                self.settled = Some(Instant::now());
            } else {
                UNSETTLED_TICKS.fetch_add(1, Relaxed);
            }
        }
        self.settled.is_some()
    }
    fn settled_for(&self, ms: u64) -> bool {
        self.adopted || self.settled.is_some_and(|t| t.elapsed() >= Duration::from_millis(ms))
    }
    /// The create params must outlive the world's use of them: freed only 3 s after the manager is done.
    fn params_cleanup(&mut self) {
        self.settle();
        if self.settled_for(3000) && self.born.elapsed() >= Duration::from_millis(g::vehicle_params::KEEP_MS + 500) {
            if let Some(p) = self.params.take() {
                p.cleanup();
            }
        }
    }
    fn remove(mut self) {
        if self.live() && !self.adopted {
            if self.old_enough() {
                unsafe { release_and_delete(self.ptr) };
            } else if let (Some(slot), Ok(mut g)) = (engine::Pool::Vehicles.slot_of(self.ptr), CAR_GRAVE.lock()) {
                // Too young to delete safely: the tick deletes it once it is old enough (if that slot still
                // holds this very car: c93-22 went down at load with pointer-only bookkeeping).
                g.push((self.ptr, slot, self.born, self.settled));
                // Out of the way meanwhile (c93-22/23: a young car left standing inside the local player's
                // own car at load took the game down): 300 m straight up, it is gone before it lands.
                unsafe {
                    let at = engine::position(self.ptr);
                    engine::set_entity_position(self.ptr, Vec3::new(at.x, at.y, at.z + 300.0), true);
                }
            }
        }
        // Params freed only once the world is done with them.
        if self.settled_for(3000) && self.born.elapsed() >= Duration::from_millis(g::vehicle_params::KEEP_MS + 500) {
            if let Some(p) = self.params.take() {
                p.cleanup();
            }
        } else if let Some(p) = self.params.take() {
            std::mem::forget(p); // leak one small block rather than free it under the game
        }
    }
}

/// Heading (radians, as `math::heading_of`) of a rotation quaternion (x, y, z, w).
fn quat_heading(q: [f32; 4]) -> f32 {
    let [x, y, z, w] = q;
    let fx = 2.0 * (x * y - w * z);
    let fy = 1.0 - 2.0 * (x * x + z * z);
    (-fx).atan2(fy)
}

/// The items a ped wears now (A77): captured into a temporary outfit, read, released.
///
/// # Safety
/// `ped` must be a live ped; inside the hook.
unsafe fn read_outfit(ped: usize) -> Option<Vec<[u32; 2]>> {
    // A126 (the 0.0.73 multi-player test: both joiners' games went down in this call, each seconds after it
    // had become the ambient host and was capturing its NPCs' outfits): the title's capture (fn 0x1AD8E10)
    // reads the ped's clothing component at +0x154 without checking the lookup (snotyep: read of 0x154 at
    // image+0x1AD8E8D), and the handle is resolved through the entity's own vtable (InkyScud: fault at
    // image+0x526E35D, an entity that was no longer one). Only a ped that is in the pool now and has the
    // component is captured.
    if engine::Pool::Peds.slot_of(ped).is_none() || ped_cloth(ped).is_none() {
        OUTFIT_CAPTURES_SKIPPED.fetch_add(1, Relaxed);
        return None;
    }
    let h = cmd::call(&g::OUTFIT_CREATE, &Args::new(), 1).u32();
    if h & 0xffff == 0xffff {
        return None;
    }
    let ok = cmd::call(&g::OUTFIT_CAPTURE_PED, Args::new().handle(Handle(engine::script_handle(ped))).u32(h), 1).bool();
    let items = if ok { engine::outfit_items(h) } else { None };
    let (scale, refs) = if ok { outfit_refs(h) } else { (0.0, Vec::new()) };
    cmd::call(&g::OUTFIT_RELEASE, Args::new().u32(h), 0);
    items.filter(|i| !i.is_empty() || !refs.is_empty()).map(|i| outfit_pack(i, scale, &refs))
}

/// A115: the pair that starts the extra part of an outfit list on the wire ("RVO1", then the number of asset
/// references): `[OUTFIT_EXT, n]`, `[f32 bits, 0]`, then n references of 3 words each, padded to whole pairs.
pub(super) const OUTFIT_EXT: u32 = 0x5256_4F31;
/// A115: the list as it goes out: the items, then the outfit's asset references (at most 6) and its float.
/// Without references the list is the items alone, as before 0.0.64. A build that does not know the extra
/// part offers its pairs to the add-item command, which finds no such items and refuses them.
pub(super) fn outfit_pack(mut items: Vec<[u32; 2]>, scale: f32, refs: &[[u32; 3]]) -> Vec<[u32; 2]> {
    let refs = &refs[..refs.len().min(6)];
    if refs.is_empty() {
        items.truncate(revived_proto::MAX_OUTFIT);
        return items;
    }
    let mut tail: Vec<u32> = vec![OUTFIT_EXT, refs.len() as u32, scale.to_bits(), 0];
    tail.extend(refs.iter().flatten());
    if tail.len() % 2 == 1 {
        tail.push(0);
    }
    items.truncate(revived_proto::MAX_OUTFIT - tail.len() / 2);
    items.extend(tail.chunks(2).map(|c| [c[0], c[1]]));
    items
}
/// A115: the items, the float and the asset references of a list made by [`outfit_pack`] (or a plain one).
pub(super) fn outfit_unpack(list: &[[u32; 2]]) -> (&[[u32; 2]], f32, Vec<[u32; 3]>) {
    for (i, [m, n]) in list.iter().enumerate() {
        let n = *n as usize;
        if *m == OUTFIT_EXT && (1..=6).contains(&n) && i + 2 + (3 * n).div_ceil(2) == list.len() {
            let words: Vec<u32> = list[i + 2..].iter().flatten().copied().collect();
            return (&list[..i], f32::from_bits(list[i + 1][0]), words.chunks(3).take(n).map(|c| [c[0], c[1], c[2]]).collect());
        }
    }
    (list, 0.0, Vec::new())
}
/// A115: what the title's capture of a ped (fn 0x1AD8E10) puts into an outfit besides the item pairs: one
/// 12-byte asset reference per body entry of the ped's clothing component (the outfit assets the ped was
/// dressed from: its body and base clothes; entry +0x68 capacity, +0x6C count, +0x70 pointer) and a float
/// at +0x5C (from the first body entry, fn 0x2778A70). Until 0.0.63 only the item pairs were sent, so a copy
/// was dressed in loose items without the outfit they belong to: about half took, and some copies had no
/// body under their accessories (the tester's screenshot of 2026-12-08, a bare NPC on the client).
pub(super) unsafe fn outfit_refs(h: u32) -> (f32, Vec<[u32; 3]>) {
    let lock = viper_rt::link::game_addr(g::OUTFIT_LOCK);
    let enter: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_ENTER.rva));
    let leave: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_LEAVE.rva));
    let lookup: extern "C" fn(u32) -> usize = core::mem::transmute(viper_rt::link::game_addr(g::OUTFIT_LOOKUP.rva));
    enter(lock);
    let e = lookup(h);
    let mut out = (0.0, Vec::new());
    if super::mem::ptr_ok(e) {
        let n = super::mem::read::<u32>(e + 0x6C).min(6) as usize;
        let p = super::mem::read::<usize>(e + 0x70);
        if n != 0 && super::mem::ptr_ok(p) {
            out.1 = (0..n).map(|i| [super::mem::read::<u32>(p + 12 * i), super::mem::read::<u32>(p + 12 * i + 4), super::mem::read::<u32>(p + 12 * i + 8)]).collect();
        }
        out.0 = super::mem::read::<f32>(e + 0x5C);
    }
    leave(lock);
    out
}
/// A115: writes asset references and the float into outfit `h` the way the capture does (its code at
/// 0x1AD90AB..0x1AD910D: array from the title's allocator, 12 bytes each; fn 0x2778A70 for the float), under
/// the outfit lock, after checking the title's bytes at those places. Only with `REVIVED_OUTFIT_REFS=1`.
static FORCE_REFS: AtomicBool = AtomicBool::new(false);
unsafe fn outfit_set_refs(h: u32, scale: f32, refs: &[[u32; 3]]) -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    static ENV: OnceLock<bool> = OnceLock::new();
    // c93-56: game 2 went down in a title worker (image+0x50B42E7, read of 0) ten seconds after it began
    // dressing copies this way (their assets were not streamed first), so it is off unless
    // REVIVED_OUTFIT_REFS=1, or for a reference whose asset is loaded (`body_ref_mode` 3).
    if !(*ENV.get_or_init(|| std::env::var("REVIVED_OUTFIT_REFS").is_ok_and(|v| v == "1")) || FORCE_REFS.load(Relaxed)) {
        return false;
    }
    let ok = *OK.get_or_init(|| {
        let (mut a, mut b, mut c, mut d) = ([0u8; 17], [0u8; 8], [0u8; 3], [0u8; 5]);
        super::mem::read_into(viper_rt::link::game_addr(0x01AD_90AB), &mut a)
            && a == [0x4a, 0x8d, 0x04, 0xbd, 0x00, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x14, 0x40, 0xe8, 0x84, 0x30, 0x2c, 0x03]
            && super::mem::read_into(viper_rt::link::game_addr(0x01AD_90E9), &mut b)
            && b == [0x4c, 0x89, 0x76, 0x70, 0x44, 0x89, 0x7e, 0x68]
            && super::mem::read_into(viper_rt::link::game_addr(0x01AD_90FA), &mut c)
            && c == [0x89, 0x46, 0x6c]
            && super::mem::read_into(viper_rt::link::game_addr(0x0277_8A88), &mut d)
            && d == [0xc5, 0xfa, 0x11, 0x70, 0x5c]
    });
    if !ok || refs.is_empty() || refs.len() > 6 {
        return false;
    }
    let alloc: extern "C" fn(u32, usize) -> usize = core::mem::transmute(viper_rt::link::game_addr(0x04D9_C140));
    let free: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(0x04D9_C130));
    let lock = viper_rt::link::game_addr(g::OUTFIT_LOCK);
    let enter: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_ENTER.rva));
    let leave: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_LEAVE.rva));
    let lookup: extern "C" fn(u32) -> usize = core::mem::transmute(viper_rt::link::game_addr(g::OUTFIT_LOOKUP.rva));
    enter(lock);
    let e = lookup(h);
    let mut done = false;
    // As the capture: only an outfit that is in use (+0x7B) and not requested yet (+0x7C).
    if super::mem::ptr_ok(e) && super::mem::read::<u8>(e + 0x7B) == 1 && super::mem::read::<u8>(e + 0x7C) == 0 {
        let new = alloc(4, refs.len() * 12);
        if super::mem::ptr_ok(new) {
            for (i, r) in refs.iter().enumerate() {
                for (j, w) in r.iter().enumerate() {
                    core::ptr::write_unaligned((new + 12 * i + 4 * j) as *mut u32, *w);
                }
            }
            let old = super::mem::read::<usize>(e + 0x70);
            core::ptr::write_unaligned((e + 0x70) as *mut usize, new);
            core::ptr::write_unaligned((e + 0x68) as *mut u32, refs.len() as u32);
            core::ptr::write_unaligned((e + 0x6C) as *mut u32, refs.len() as u32);
            core::ptr::write_unaligned((e + 0x5C) as *mut f32, scale);
            if super::mem::ptr_ok(old) {
                free(old);
            }
            OUTFIT_REFS_SET.fetch_add(1, Relaxed);
            done = true;
        }
    }
    leave(lock);
    done
}
/// A115: how copies get the outfit asset of their original: `REVIVED_OUTFIT_PRESET` = 3 (the default) the
/// asset alone, 0 not at all (items only, as up to 0.0.63), 1 the asset and then the items, 2 the asset alone
/// for even keys and the asset then the items for odd ones. c93-57 measured mode 2: with the asset alone 22
/// of 23 copies wore exactly their original's outfit (737 of 738 items); with the items applied after it 7
/// of 18 (396 of 550 items) — the item outfit replaces what the asset put on.
pub(super) fn outfit_preset_mode() -> u8 {
    static M: OnceLock<u8> = OnceLock::new();
    *M.get_or_init(|| std::env::var("REVIVED_OUTFIT_PRESET").ok().and_then(|v| v.trim().parse().ok()).filter(|m| *m <= 3).unwrap_or(3))
}
/// A115: starts streaming the outfit asset behind a 12-byte reference, the way the title's script outfit
/// request does for its own reference (fn 0x27993D0 at 0x2799457: `OutfitRef_Stream(out, ref, owner, 16 zero
/// bytes, two 32-byte completion functors)`, owner 6 = scripts). The request id it writes is the reference
/// itself when the title took it.
unsafe fn preset_stream(r: [u32; 3]) -> bool {
    let f: extern "C" fn(*mut u32, *const u32, u8, *const u64, *const u64, *const u64) -> usize =
        core::mem::transmute(viper_rt::link::game_addr(g::OUTFIT_REF_STREAM.rva));
    let (mut out, z16, done, failed) = ([0u32; 3], [0u64; 2], [0u64; 4], [0u64; 4]);
    f(out.as_mut_ptr(), r.as_ptr(), g::outfit::OWNER_SCRIPT as u8, z16.as_ptr(), done.as_ptr(), failed.as_ptr());
    out == r
}
/// A115: an outfit asset reference for a ped model, picked by the title's own builder for a new ped
/// (`Ped_BuildDefaultOutfitRef(out12, model hash, 0)` -> fn 0x75F310: one of the model's presets). None if
/// the title gave its "no outfit" value (not a ped model, no presets).
unsafe fn preset_default(model: u64) -> Option<[u32; 3]> {
    let f: extern "C" fn(*mut u32, u64, usize) -> usize = core::mem::transmute(viper_rt::link::game_addr(g::PED_DEFAULT_OUTFIT_REF.rva));
    let mut out = [0u32; 3];
    f(out.as_mut_ptr(), model, 0);
    // As every reference read from a ped so far: top byte ff, kind 4 in the low nibble (ff070404, ff030404).
    (out[0] != 0 && out[2] >> 24 == 0xff && out[2] & 0xf == 4).then_some(out)
}
pub(super) static PRESETS_PROVISIONAL: AtomicU64 = AtomicU64::new(0);
pub(super) static PRESETS_STREAMED: AtomicU64 = AtomicU64::new(0);
pub(super) static PRESETS_APPLIED: AtomicU64 = AtomicU64::new(0);
pub(super) static PRESETS_GAVE_UP: AtomicU64 = AtomicU64::new(0);
/// A115: outfits that got their asset references written.
pub(super) static OUTFIT_REFS_SET: AtomicU64 = AtomicU64::new(0);
/// A115 diagnostic: outfit `h` as the title holds it: item count, float, asset references and the two
/// property maps (+0x18 and +0x30: sorted flag, pointer at +8, u16 count at +0x10; 24-byte records of
/// key, capacity, count, pointer to u32 values).
pub(super) unsafe fn outfit_dump(h: u32) -> String {
    let lookup: extern "C" fn(u32) -> usize = core::mem::transmute(viper_rt::link::game_addr(g::OUTFIT_LOOKUP.rva));
    let (scale, refs) = outfit_refs(h);
    let items = engine::outfit_items(h).map_or(0, |i| i.len());
    let e = lookup(h);
    let map = |at: usize| -> String {
        if !super::mem::ptr_ok(e) {
            return String::new();
        }
        let (p, n) = (super::mem::read::<usize>(e + at + 8), super::mem::read::<u16>(e + at + 0x10).min(12) as usize);
        if !super::mem::ptr_ok(p) {
            return format!("n={n}");
        }
        (0..n)
            .map(|i| {
                let r = p + 24 * i;
                let (key, cnt, vp) = (super::mem::read::<u32>(r), super::mem::read::<u32>(r + 0xC).min(6) as usize, super::mem::read::<usize>(r + 0x10));
                let vals: Vec<String> = if super::mem::ptr_ok(vp) { (0..cnt).map(|j| format!("{:x}", super::mem::read::<u32>(vp + 4 * j))).collect() } else { Vec::new() };
                format!("{key:08x}x{}:{}", super::mem::read::<u32>(r + 0xC), vals.join("/"))
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let head = if super::mem::ptr_ok(e) { format!("{:08x}", super::mem::read::<u32>(e + 0x10)) } else { "-".into() };
    format!(
        "items={items} head={head} scale={scale:.3} refs=[{}] mapA=[{}] mapB=[{}]",
        refs.iter().map(|r| format!("{:08x}.{:08x}.{:08x}", r[0], r[1], r[2])).collect::<Vec<_>>().join(" "),
        map(0x18),
        map(0x30)
    )
}

/// The game's exit task (`TASK_LEAVE_VEHICLE`): with its animation, or warped out at once (`0x8`).
///
/// # Safety
/// `ped` and `veh` must be live; inside the hook.
unsafe fn leave_vehicle(ped: usize, veh: usize, warp: bool) {
    cmd::call(
        &g::TASK_LEAVE_VEHICLE,
        Args::new()
            .handle(Handle(engine::script_handle(ped)))
            .handle(Handle(engine::script_handle(veh)))
            .u32(if warp { 0x8 } else { 0 })
            .handle(Handle::NONE)
            .f32(0.0)
            .i32(0),
        0,
    );
}

/// A78: outcome of one [`arm`] step.
enum Arm {
    Same,
    Waiting,
    Drawn,
    Unknown,
}

/// A99: on-foot body correction (snap and stand hold); REVIVED_FOOT_SYNC=0 turns it off.
fn foot_sync() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_FOOT_SYNC").as_deref() != Ok("0"))
}

const N_TASK_STAND_STILL: u64 = 0x126C_E6A6_6E64_1EC1;

/// Unarmed (WEAPON_UNARMED).
const UNARMED: u32 = 0xA271_9263;

/// A78: makes `actor` show `want` (0 = put it away): gives the weapon into the body's inventory,
/// then (once the item is there, as VIper's own give_weapon does) enables weapons and draws it.
///
/// # Safety
/// `actor` must be a live body; inside the hook.
/// Rounds `ped` has for `weapon` (None: no such item). The command takes the item's 16-byte key by pointer.
unsafe fn ammo_of(ped: usize, weapon: u32) -> Option<i32> {
    let inv = engine::inventory(ped);
    let item = if inv == 0 { 0 } else { engine::find_item(inv, weapon) };
    if item == 0 {
        return None;
    }
    let k0 = engine::rd::<u64>(item + viper_rt::layout::game::inventory::ITEM_KEY);
    let k1 = engine::rd::<u64>(item + viper_rt::layout::game::inventory::ITEM_KEY + 8);
    let key = [(k0 >> 32) as u32, k0 as u32, (k1 >> 32) as u32, k1 as u32];
    Some(cmd::call(&g::GET_AMMO_IN_PED_WEAPON, Args::new().handle(Handle(engine::script_handle(ped))).ptr(key.as_ptr()), 1).i32())
}

/// A98: the two equip-slot hashes (the HUD's held value is `a ^ b` when they differ).
pub(super) unsafe fn equip_slots(ped: usize) -> Option<(u32, u32)> {
    let mgr = core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(viper_rt::link::game_addr(g::PED_WEAPON_MGR_COMPONENT.rva));
    let wm = mgr(engine::entity_id(ped));
    if wm == 0 {
        return None;
    }
    let get = core::mem::transmute::<usize, extern "C" fn(usize, u32) -> u32>(viper_rt::link::game_addr(g::EQUIP_SLOTS_GET_WEAPON_HASH.rva));
    let slots = wm + g::WEAPON_MGR_EQUIP_SLOTS;
    Some((get(slots, 0), get(slots, 1)))
}

/// A98: what `ped` holds as an inventory item hash: whichever of slot 0, slot 1 or the HUD value is a weapon
/// this ped has. Falls back to the HUD value (the old behaviour) when none is.
pub(super) unsafe fn held_item(ped: usize) -> u32 {
    let hud = engine::held_weapon(ped);
    let Some((a, b)) = equip_slots(ped) else { return hud };
    if hud == 0 || hud == UNARMED {
        return hud;
    }
    if engine::weapon_exists(hud) {
        return hud;
    }
    // c93-12: slot 1 is 0 and slot 0 is the hash at +0x20 of the equipped weapon's info object (the slot
    // getter reads [[slot+0x28]+0x20]), not the item's hash. Map it back through every weapon item's info.
    let _ = (a, b);
    if let Some(i) = item_of_info(hud) {
        return i;
    }
    // c93-13: that map misses too (6 entries). Look in the equipped object itself and the info it points to
    // (+0x28) for a hash that is a weapon item this ped carries; remembered per HUD value.
    static SEEN: Mutex<BTreeMap<u32, u32>> = Mutex::new(BTreeMap::new());
    if let Some(i) = SEEN.lock().ok().and_then(|m| m.get(&hud).copied()) {
        return if i == 0 { hud } else { i };
    }
    let mut found = 0u32;
    let code = viper_rt::link::game_addr(0x00C1_7404);
    // The slot getter's inner call (verified: `call +0x17` at 0xC17404 -> 0xC17420 returns the slot object).
    if super::mem::read::<u8>(code) == 0xE8 && super::mem::read::<i32>(code + 1) == 0x17 {
        let mgr = core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(viper_rt::link::game_addr(g::PED_WEAPON_MGR_COMPONENT.rva));
        let wm = mgr(engine::entity_id(ped));
        let slot_obj = core::mem::transmute::<usize, extern "C" fn(usize, u32) -> usize>(viper_rt::link::game_addr(0x00C1_7420));
        let obj = if wm == 0 { 0 } else { slot_obj(wm + g::WEAPON_MGR_EQUIP_SLOTS, 0) };
        let inv = engine::inventory(ped);
        let mut note = String::new();
        if super::mem::ptr_ok(obj) && inv != 0 {
            let info = super::mem::read::<usize>(obj + 0x28);
            'scan: for (name, base) in [("info", info), ("slot", obj)] {
                if !super::mem::ptr_ok(base) {
                    continue;
                }
                for off in (0..0x120usize).step_by(4) {
                    let v = super::mem::read::<u32>(base + off);
                    if v != 0 && v != hud && v != UNARMED && engine::weapon_exists(v) && engine::find_item(inv, v) != 0 {
                        found = v;
                        note = format!("{hud:08x}->{v:08x}@{name}+{off:#x}");
                        break 'scan;
                    }
                }
            }
        }
        if let Ok(mut l) = INFO_NOTE.lock() {
            if l.len() < 400 {
                l.push_str(&format!(" {}", if note.is_empty() { format!("{hud:08x}->none") } else { note }));
            }
        }
    }
    if let Ok(mut m) = SEEN.lock() {
        m.insert(hud, found);
    }
    if found == 0 { hud } else { found }
}

/// A98: weapon-info hash (what the HUD/equip slot reads) -> inventory item hash, for every weapon item.
fn item_of_info(info_hash: u32) -> Option<u32> {
    static MAP: OnceLock<std::collections::HashMap<u32, u32>> = OnceLock::new();
    let map = MAP.get_or_init(|| {
        let mut m = std::collections::HashMap::new();
        // SAFETY: records the game's own lookup returned; read through the checked reader.
        unsafe {
            let find = core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(viper_rt::link::game_addr(g::WEAPON_INFO_FIND.rva));
            for e in engine::weapon_items() {
                let info = find(e.hash);
                if !super::mem::ptr_ok(info) {
                    continue;
                }
                let data = super::mem::read::<usize>(info + g::WEAPON_INFO_DATA);
                for obj in [info, data] {
                    if super::mem::ptr_ok(obj) {
                        let h = super::mem::read::<u32>(obj + 0x20);
                        if h != 0 && h != e.hash {
                            m.entry(h).or_insert(e.hash);
                        }
                    }
                }
            }
        }
        if let Ok(mut l) = INFO_NOTE.lock() {
            *l = format!("info_map={}", m.len());
        }
        m
    });
    map.get(&info_hash).copied()
}
pub(super) static INFO_NOTE: Mutex<String> = Mutex::new(String::new());

/// A103: velocity-driven following for on-foot bodies. `REVIVED_FOOT_VEL=1` turns it on at start; the test
/// command `footvel on|off` switches it while running.
pub(super) static FOOT_VEL: AtomicU32 = AtomicU32::new(2);
fn foot_vel() -> bool {
    match FOOT_VEL.load(Relaxed) {
        2 => {
            let on = std::env::var("REVIVED_FOOT_VEL").is_ok_and(|v| v == "1");
            FOOT_VEL.store(on as u32, Relaxed);
            on
        }
        v => v == 1,
    }
}

/// Test switches (command file): stop the watch step's warps; stop applying the host's ambient entities.
pub(crate) static TEST_WATCH_OFF: AtomicBool = AtomicBool::new(false);
pub(super) static TEST_AMBIENT_OFF: AtomicBool = AtomicBool::new(false);
/// Bits: 1 = no parked copies, 2 = no traffic copies, 4 = don't clear our own traffic/parked cars,
/// 8 = traffic copies made but not steered, 16 = steered without the angular-velocity native.
pub(super) static TEST_AMB_PARTS_OFF: AtomicU32 = AtomicU32::new(0);
/// How many traffic copies this client keeps at most (24; lowered by the test command `amb cap N`).
pub(super) static TEST_AMB_CAP: AtomicU32 = AtomicU32::new(24);
/// Traffic copies are only made within this many metres of the local player (test command `amb radius N`).
pub(super) static TEST_AMB_RADIUS: AtomicU32 = AtomicU32::new(150);

/// c93-24 (opt-in, REVIVED_AMB_MISSION=1): traffic copies are marked as mission entities so the title's
/// population code leaves them alone (it removes, reuses or takes over empty random cars on a road), and
/// released again just before we delete them.
fn amb_mission() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_AMB_MISSION").is_ok_and(|v| v == "1"))
}
pub(super) static MISSION_MARKED: AtomicU64 = AtomicU64::new(0);
/// A106: ambient copies removed because the host's key came back for a car of another model.
static KEY_REUSED: AtomicU64 = AtomicU64::new(0);
/// A106: true when our copy's model (if any) is known and differs from a known incoming model.
fn model_changed(ours: Option<u32>, incoming: u32) -> bool {
    ours.is_some_and(|m| m != 0 && incoming != 0 && m != incoming)
}
const N_SET_ENTITY_AS_MISSION_ENTITY: u64 = 0xF7D1_A791_23E6_3D77;
static N_RELEASE: AtomicU64 = AtomicU64::new(0);
unsafe fn release_and_delete(veh: usize) {
    // A vehicle deleted while still on the pending set would leave its id there for good.
    veh_pending_drop(veh);
    if engine::delete_vehicle(veh) {
        return;
    }
    let f = N_RELEASE.load(Relaxed) as usize;
    if amb_mission() && f != 0 {
        // delete_vehicle refuses script-owned cars: give it back to the population first.
        cmd::invoke(f, Args::new().handle(Handle(engine::script_handle(veh))).bool(false).bool(false), 0);
        engine::delete_vehicle(veh);
    }
}

/// A111: the jack guard (`REVIVED_CAR_GUARD=0` turns it off).
fn car_guard_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_CAR_GUARD").map_or(true, |v| v != "0"))
}
fn body_fire() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_BODY_FIRE").is_ok_and(|v| v == "1"))
}
pub(super) static BODY_SHOOTING_TICKS: AtomicU64 = AtomicU64::new(0);
const N_SET_PED_INFINITE_AMMO_CLIP: u64 = 0x4943_58BE_0455_E1F9;
const N_REFILL_AMMO_IN_CURRENT_PED_WEAPON: u64 = 0x543F_AA0B_F5D5_4848;
const N_IS_PED_SHOOTING: u64 = 0x32F8_0E5E_CB9E_97D7;

/// Whether the world entity manager still lists `ent` as pending registration: the title's own check
/// (fn 0x3DBB70(manager, entity), which its update scheduler calls before it lets an entity update; it
/// dispatches on the entity type and takes that type's table lock for reading).
pub(super) unsafe fn world_pending(ent: usize) -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    let at = viper_rt::link::game_addr(0x003D_BB70);
    // `movzx eax, byte [rdx+0x30]; cmp eax, 4`: the build this was read from.
    let ok = *OK.get_or_init(|| {
        let mut b = [0u8; 7];
        super::mem::read_into(at, &mut b) && b == [0x0F, 0xB6, 0x42, 0x30, 0x83, 0xF8, 0x04]
    });
    if !ok {
        return false;
    }
    let mgr = super::mem::read::<usize>(viper_rt::link::game_addr(g::WORLD_ENTITY_MANAGER as _));
    if !super::mem::ptr_ok(mgr) {
        return false;
    }
    core::mem::transmute::<usize, extern "C" fn(usize, usize) -> u8>(at)(mgr, ent) != 0
}

/// The world entity manager's three "pending creation" sets (read from the title, 1.0.2.1): fixed arrays
/// `{u32 capacity (100), u32 count, u32 ids[100]}` at manager +0x2F60 (objects), +0x30F8 (peds) and
/// +0x3290 (vehicles), each with a reader/writer lock word at +0x3428, +0x3440, +0x3458. The title's
/// insert (fn 0x20A34A0) has no bounds check, and the vehicle set ends exactly where the object lock
/// begins: the 101st pending vehicle's id is written onto the object lock word, after which every user
/// of that lock waits for ever (the busy-road freeze, c93-19..34). Returns (count, capacity, lock word)
/// for objects, peds, vehicles.
pub(super) fn world_tables() -> Option<[(u32, u32, u32); 3]> {
    // SAFETY: plain reads of a game global and of fields inside the manager it points at.
    unsafe {
        let mgr = super::mem::read::<usize>(viper_rt::link::game_addr(g::WORLD_ENTITY_MANAGER as _));
        if !super::mem::ptr_ok(mgr) {
            return None;
        }
        let t = |table: usize, lock: usize| {
            (super::mem::read::<u32>(mgr + table + 4), super::mem::read::<u32>(mgr + table), super::mem::read::<u32>(mgr + lock))
        };
        Some([t(0x2F60, 0x3428), t(0x30F8, 0x3440), t(0x3290, 0x3458)])
    }
}
pub(super) fn world_tables_line() -> String {
    match world_tables() {
        Some([o, p, v]) => format!(
            "pending[obj {}/{} lock={:#x} ped {}/{} lock={:#x} veh {}/{} lock={:#x} max_veh={} finished={} dropped={} refused={}]",
            o.0, o.1, o.2, p.0, p.1, p.2, v.0, v.1, v.2,
            VEH_PENDING_MAX.load(Relaxed), VEH_FINISHED.load(Relaxed), VEH_DROPPED.load(Relaxed), VEH_REFUSED.load(Relaxed)
        ),
        None => "pending[?]".into(),
    }
}
/// Room to create one more vehicle without running the title's pending set towards its end (see
/// `world_tables`): never past 60 of 100, whatever else goes wrong.
pub(super) fn veh_room() -> bool {
    let Some([_, p, v]) = world_tables() else { return true };
    VEH_PENDING_MAX.fetch_max(v.0 as u64, Relaxed);
    let ok = v.0 < 60 && p.0 < 60 && v.1 == 100;
    if !ok {
        VEH_REFUSED.fetch_add(1, Relaxed);
    }
    ok
}
pub(super) static VEH_PENDING_MAX: AtomicU64 = AtomicU64::new(0);
/// Passes that read the car we had got out of (its doors, trunk, tyres, windows).
pub(super) static VEH_STATUS_LEFT_READ: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_FINISHED: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_DROPPED: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_REFUSED: AtomicU64 = AtomicU64::new(0);
/// How a vehicle we created is finished: 0 not at all (as before c958: it stays pending for ever),
/// 1 only taken off the pending set, 2 the title's whole post-create step.
pub(super) static FINISH_MODE: AtomicU32 = AtomicU32::new(2);

/// Takes a vehicle off the manager's pending set: the title's fn 0x3F30D40(manager, vehicle), which takes
/// the vehicle set's lock for writing and removes the id if it is there (nothing otherwise). The only
/// caller in the title is its post-create step for vehicles (fn 0xEE2BF0).
pub(super) unsafe fn veh_pending_drop(veh: usize) -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    let at = viper_rt::link::game_addr(0x03F3_0D40);
    let ok = *OK.get_or_init(|| {
        // Prologue + `mov eax, [rcx+0x3458]`, and the tail `add rdi, 0x3290; mov rdx, rdi; call 0x300210`.
        let (mut a, mut b) = ([0u8; 22], [0u8; 15]);
        super::mem::read_into(at, &mut a)
            && a == [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28, 0x8B, 0x81, 0x58, 0x34, 0x00, 0x00]
            && super::mem::read_into(at + 0xEF, &mut b)
            && b[..11] == [0x48, 0x81, 0xC7, 0x90, 0x32, 0x00, 0x00, 0x48, 0x89, 0xFA, 0xE8]
            && (0x03F3_0D40i64 + 0xEF + 15 + i32::from_le_bytes([b[11], b[12], b[13], b[14]]) as i64) == 0x0030_0210
    });
    if !ok || FINISH_MODE.load(Relaxed) == 0 {
        return false;
    }
    let mgr = super::mem::read::<usize>(viper_rt::link::game_addr(g::WORLD_ENTITY_MANAGER as _));
    if !super::mem::ptr_ok(mgr) || !world_pending(veh) {
        return false;
    }
    core::mem::transmute::<usize, extern "C" fn(usize, usize)>(at)(mgr, veh);
    VEH_DROPPED.fetch_add(1, Relaxed);
    true
}

/// What the title's vehicle spawner does once the world entity manager has processed a new vehicle
/// (its fn 0xDCD860 calls fn 0xEE2BF0(vehicle, create params) for each request it created): the title's
/// post-create step, whose last act is to take the vehicle off the pending set. viper's
/// `create_vehicle` creates and registers but never runs this, so every vehicle we made stayed pending.
pub(super) unsafe fn veh_finish(veh: usize, params: Option<usize>) {
    if let (2, Some(p)) = (FINISH_MODE.load(Relaxed), params) {
        let s: viper_rt::layout::Site = g::VEHICLE_POST_CREATE;
        if s.is_known() && world_pending(veh) {
            core::mem::transmute::<usize, extern "C" fn(usize, usize)>(viper_rt::link::game_addr(s.rva as _))(veh, p);
            VEH_FINISHED.fetch_add(1, Relaxed);
        }
    }
    veh_pending_drop(veh);
}

/// A109: what the host's ped is doing, as carried in an ambient ped's `rot[0]`/`rot[1]` (whole numbers
/// below 2^24, so they are exact as `f32` and finite): `rot[0]` = scenario type hash, low 24 bits;
/// `rot[1]` = move blend ratio * 50 (8 bits) | flags (8 bits) << 8 | scenario hash top 8 bits << 16.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(super) struct PedAct {
    pub scenario: u32,
    /// The title's desired move blend ratio (0 still, 1 walk, 2 run, 3 sprint); 0 when unknown.
    pub mbr: f32,
    pub flags: u8,
}
pub(super) mod act {
    pub const PHONE: u8 = 1 << 0;
    pub const ITEM: u8 = 1 << 1;
    pub const TALKING: u8 = 1 << 2;
    pub const IN_SCENARIO: u8 = 1 << 3;
    /// On the ground against its will and alive: writhing or ragdoll (knocked out, knocked over).
    pub const DOWN: u8 = 1 << 4;
    /// A123: cowering (the title's own `_IS_PED_COWERING`): hands over the head, crouched, in fear.
    pub const COWER: u8 = 1 << 5;
    /// A123: intimidated by a player (the title's task type 366, what `_IS_PED_INTIMIDATED` looks for):
    /// a guard on his knees with his hands out, a clerk crouched in a corner, while a gun is on them.
    pub const SURRENDER: u8 = 1 << 6;
    /// A135 (0.0.88): telling a player off (store staff, a guard warning): one of the task types seen on such peds
    /// in c93-106 (338, 343, 398, 402) runs. The copy turns to the nearest player while it lasts.
    pub const CONFRONT: u8 = 1 << 7;
}
/// A135: task types seen on staff telling a player off (c93-106; 18 left out: it runs on most peds).
const TASK_TYPES_CONFRONT: [u16; 4] = [338, 343, 398, 402];
pub(super) fn ped_act(e: &revived_proto::AmbientEntity) -> PedAct {
    let ok = |v: f32| v.is_finite() && (0.0..16_777_216.0).contains(&v) && v.fract() == 0.0;
    if !ok(e.rot[0]) || !ok(e.rot[1]) {
        return PedAct::default();
    }
    let (lo, w) = (e.rot[0] as u32, e.rot[1] as u32);
    PedAct { scenario: lo | (w >> 16) << 24, mbr: (w & 0xff) as f32 / 50.0, flags: (w >> 8) as u8 }
}
pub(super) fn ped_act_pack(a: PedAct) -> (f32, f32) {
    let m = (a.mbr.clamp(0.0, 5.0) * 50.0).round() as u32;
    ((a.scenario & 0x00FF_FFFF) as f32, (m | (a.flags as u32) << 8 | (a.scenario >> 24) << 16) as f32)
}
/// A walking speed (m/s) as the move blend ratio that gives about that speed (see c93-37's pedscan).
pub(super) fn mbr_for_speed(v: f32) -> f32 {
    if v <= 1.7 {
        ((v - 0.6) / 1.1).clamp(0.1, 1.0)
    } else if v <= 4.0 {
        1.0 + (v - 1.7) / 2.3
    } else {
        (2.0 + (v - 4.0) / 3.0).min(3.0)
    }
}
/// A ped entity's heading: from the yaw half of its quaternion only (the other two slots carry `PedAct`).
pub(super) fn ped_yaw(e: &revived_proto::AmbientEntity) -> f32 {
    quat_heading([0.0, 0.0, e.rot[2], e.rot[3]])
}
/// Kills an NPC (ours to kill: the host's ped, or a copy the host reports dead). Health to 0 kills a ped that
/// is up; a ped that is already downed (death state 4: c93-38, health 0 changed nothing on knocked-out
/// copies) gets the title's `_FORCE_PED_DEATH`. Only for a ped with the components those read.
pub(super) unsafe fn kill_npc(ped: usize, n_force: Option<usize>) -> bool {
    if !ped_has_health(ped) || engine::death_state(ped) >= g::death_state::DYING {
        return false;
    }
    if engine::death_state(ped) == g::death_state::DOWNED {
        match n_force {
            Some(n) if ped_has_tasks(ped) => {
                cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(ped))).handle(Handle::NONE).u32(0), 0);
                NPC_FORCED_DEATHS.fetch_add(1, Relaxed);
            }
            _ => return false,
        }
    } else {
        set_health(ped, 0.0);
    }
    true
}
pub(super) const N_FORCE_PED_DEATH: u64 = 0xA2BA_CC75_E317_8AAF;
static N_BULLET_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Bullets fired to finish downed peds (hosts' originals and copies).
pub(super) static DOWNED_SHOTS: AtomicU64 = AtomicU64::new(0);
/// A bullet of 1000 points into `ped` from half a metre, from a different side each `attempt` (c93-93-dry:
/// six from the same side all missed one NPC behind a counter): above, then the four sides.
pub(super) unsafe fn deadly_bullet(f: usize, ped: usize, owner: Handle, attempt: u32) {
    let c = engine::position(ped);
    let (dx, dy, dz) = [(0.0, 0.05, 1.1), (0.5, 0.0, 0.35), (-0.5, 0.0, 0.35), (0.0, 0.5, 0.35), (0.0, -0.5, 0.35)][(attempt % 5) as usize];
    cmd::invoke(
        f,
        Args::new().vec3(Vec3::new(c.x + dx, c.y + dy, c.z + dz)).vec3(Vec3::new(c.x, c.y, c.z + 0.25)).i32(1000).bool(true).u32(0x7f02_43fe).handle(owner).bool(true).f32(-1.0).bool(false).handle(owner).handle(Handle::NONE),
        0,
    );
}
pub(super) static NPC_FORCED_DEATHS: AtomicU64 = AtomicU64::new(0);
/// Whether a ped has the health component the title's `CPed::SetHealth` (fn 0x191D9B0) writes. c93-37: that
/// function looks it up (fn 0x5049640), on a miss asks fn 0x1A61C00 for one and uses the answer unchecked;
/// for a far, simplified ped that answer was null and the host's game went down. No health is set on a ped
/// without the component.
pub(super) unsafe fn ped_has_health(ped: usize) -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    let at = viper_rt::link::game_addr(0x0504_9640);
    let ok = *OK.get_or_init(|| {
        let mut a = [0u8; 12];
        super::mem::read_into(at, &mut a) && a == [0xB8, 0x11, 0x05, 0x00, 0x00, 0x48, 0x8D, 0x15, 0x64, 0x5D, 0xB7, 0x05]
    });
    ok && core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(at)(engine::entity_id(ped)) != 0
}
/// A115: a ped's clothing component (component 7 of ped entities, the title's lookup fn 0x50A16E0) as the
/// title's outfit capture (fn 0x1AD8E10) reads it: the number of body entries at +0x154, the body kind the
/// items are resolved under (fn 0x537E320: byte +0x184 of the first body entry, or 2 when there is none) and
/// the number of equipped item instances at +0x160. None: no such component.
pub(super) unsafe fn ped_cloth(ped: usize) -> Option<(u32, u8, u32)> {
    static OK: OnceLock<bool> = OnceLock::new();
    let at = viper_rt::link::game_addr(0x050A_16E0);
    let ok = *OK.get_or_init(|| {
        let mut a = [0u8; 14];
        super::mem::read_into(at, &mut a) && a == [0x89, 0xC8, 0x25, 0x00, 0x00, 0x3E, 0x00, 0x3D, 0x00, 0x00, 0x06, 0x00, 0x75, 0x34]
    });
    if !ok {
        return None;
    }
    let comp = core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(at)(engine::entity_id(ped));
    if !super::mem::ptr_ok(comp) {
        return None;
    }
    let bodies = super::mem::read::<u32>(comp + 0x154);
    let list = super::mem::read::<usize>(comp + 0x158);
    let kind = if bodies != 0 && super::mem::ptr_ok(list) {
        Some(super::mem::read::<usize>(list)).filter(|p| super::mem::ptr_ok(*p)).map_or(0xff, |p| super::mem::read::<u8>(p + 0x184))
    } else {
        2
    };
    Some((bodies, kind, super::mem::read::<u32>(comp + 0x160)))
}
/// Whether a ped has the component the title's writhe query reads (lookup fn 0x4FA1860). c93-53: the title's
/// IS_PED_IN_WRITHE (fn 0x44C06E0 -> 0x44F4190) reads `[component + 0xE5D]` without checking the lookup's
/// result; asked about a ped that has none, right after the area changed hands, it took the old host's game
/// down. The same lookup is checked by IS_PED_SHOOTING (fn 0x2144960). No writhe query for such a ped, and
/// no such ped is taken over as a copy.
pub(super) unsafe fn ped_has_writhe(ped: usize) -> bool {
    ped_comp(0, ped)
}
/// The ped component lookups asked directly (each `fn(entity id) -> component or null`, checked by its first
/// 14 bytes before the first call): [0] fn 0x4FA1860, the writhe query's; [1] fn 0x4E371C0 and [2] fn
/// 0x4EF6280, read by the title's task-giving helper (fn 0x1A5F680, the first unchecked at 0x1A5F984); [3] fn
/// 0x4E59150, read unchecked by CLEAR_PED_TASKS_IMMEDIATELY's worker (fn 0x44CB70 at 0x44CBD8).
/// [4] fn 0x4F03110: read unchecked by HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY's worker (fn 0x20844C0 at 0x20846A0).
const PED_COMPS: [(u32, u8); 5] = [(0x04FA_1860, 0x3A), (0x04E3_71C0, 0x34), (0x04EF_6280, 0x3A), (0x04E5_9150, 0x3A), (0x04F0_3110, 0x23)];
pub(super) unsafe fn ped_comp(i: usize, ped: usize) -> bool {
    static OK: [OnceLock<bool>; 5] = [OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let (rva, jne) = PED_COMPS[i];
    let at = viper_rt::link::game_addr(rva);
    let ok = *OK[i].get_or_init(|| {
        let mut a = [0u8; 14];
        super::mem::read_into(at, &mut a) && a == [0x89, 0xC8, 0x25, 0x00, 0x00, 0x3E, 0x00, 0x3D, 0x00, 0x00, 0x06, 0x00, 0x75, jne]
    });
    ok && super::mem::ptr_ok(core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(at)(engine::entity_id(ped)))
}
/// A118: whether one of this game's own peds can be driven as a copy: it has every component the queries and
/// tasks used on copies read (c93-53).
pub(super) unsafe fn ped_claimable(ped: usize) -> bool {
    ped_has_tasks(ped) && (0..4).all(|i| ped_comp(i, ped))
}
/// The component of the ped `ped_task_list` was last asked about (0: it has none).
static PED_TASK_COMP: AtomicU64 = AtomicU64::new(0);
/// Whether a ped has the component the title's task queries read (its component 0x46). c93-36: the title's
/// GET_ITEM_INTERACTION_STATE (fn 0x44BEF20 → 0x44F5BC0) reads `[component + 0x658]` without checking the
/// lookup's result and took the host's game down on a ped that has none. No task query is made for such a ped.
pub(super) unsafe fn ped_has_tasks(ped: usize) -> bool {
    ped_task_list(ped);
    PED_TASK_COMP.load(Relaxed) != 0
}
/// A109: ped copies take the host ped's scenario. On by default from 0.0.57 (four two-game runs with it on);
/// `REVIVED_NPC_ACT=0` turns it off, `amb act on|off` switches it in a test.
pub(super) static ACT_ON: AtomicBool = AtomicBool::new(true);
pub(super) static ACT_SCENARIOS: AtomicU64 = AtomicU64::new(0);
pub(super) static PED_WARPS: AtomicU64 = AtomicU64::new(0);
pub(super) static PED_UNSEATED: AtomicU64 = AtomicU64::new(0);
/// Per copy (host key): warps, and the last one's error, height difference and the host ped's speed.
pub(super) static PED_WARP_LOG: Mutex<BTreeMap<u16, (u32, f32, f32, f32)>> = Mutex::new(BTreeMap::new());
pub(super) static CAR_REST_TICKS: AtomicU64 = AtomicU64::new(0);
/// 0.0.85: ticks a standing car copy was left alone because it could not get closer to its spot.
pub(super) static CAR_BLOCKED_TICKS: AtomicU64 = AtomicU64::new(0);
pub(super) static JOLTS: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_SCARED: AtomicU64 = AtomicU64::new(0);
const N_TASK_FLEE_PED: u64 = 0x9202_8316_02BA_E8A5;
/// A116 (NativeDB 1794606036): GET_CURRENT_TARGET_FOR_PED(ped) -> entity; GET_PED_RELATIONSHIP_GROUP_HASH(ped);
/// IS_PED_AIMING_FROM_COVER(ped) / IS_PED_GOING_INTO_COVER(ped) -> int; TASK_COMBAT_PED(ped, target, uint, int,
/// int, int); GET_PLAYER_WANTED_LEVEL(player ped) -> int; VI_RAISE_PLAYER_WANTED_LEVEL(player ped, int);
/// CLEAR_PLAYER_WANTED_LEVEL(player ped).
const N_GET_CURRENT_TARGET_FOR_PED: u64 = 0x6BFF_5F4A_3299_015D;
const N_GET_PED_RELATIONSHIP_GROUP_HASH: u64 = 0x9D26_A0FB_8242_2FB7;
const N_IS_PED_AIMING_FROM_COVER: u64 = 0x95CC_FF1A_C667_4ED8;
const N_IS_PED_GOING_INTO_COVER: u64 = 0xC81A_652A_609A_243A;
const N_TASK_COMBAT_PED: u64 = 0xF845_3B7B_0E99_1B7B;
const N_GET_PLAYER_WANTED_LEVEL: u64 = 0xF674_0262_543A_CD06;
pub(super) const N_VI_RAISE_PLAYER_WANTED_LEVEL: u64 = 0x88C9_7E5E_37D8_2C5F;
/// SET_MAX_WANTED_LEVEL(int) / GET_MAX_WANTED_LEVEL() -> int (NativeDB 1794606036; fn 0x3E90B70, fn 0x3E86760).
const N_SET_MAX_WANTED_LEVEL: u64 = 0x11DC_91E6_D75B_42D3;
const N_GET_MAX_WANTED_LEVEL: u64 = 0x1D48_67B5_2FB3_052E;
pub(super) static WANTED_CAPS: AtomicU64 = AtomicU64::new(0);
pub(super) const N_CLEAR_PLAYER_WANTED_LEVEL: u64 = 0x6D73_8559_B1B4_6693;
/// The "COP" relationship group (the series' name hash; the value occurs 4 times in this build's code). c93-47:
/// no ped near the host had it until 70 s after the host got a wanted level, then 4 did.
pub(super) const REL_GROUP_COP: u32 = 0xA49E_591C;
/// A116 host: one armed NPC of ours.
pub(super) struct NpcCombat {
    pub(super) ped: usize,
    pub(super) weapon: u32,
    pub(super) target: u8,
    pub(super) flags: u8,
    pub(super) shots: u8,
    shot_at: Option<Instant>,
    sent: Option<((u32, u8, u8, u8), Instant)>,
    /// Rounds the ped had for its weapon when last read (a drop is shots fired).
    pub(super) ammo: Option<i32>,
}
/// A115: lets the title's outfit code take the items of an ambient ped. An item variant can carry a "fits
/// body X" property (key 0x92F4B557; fn 0x3E49960(hash, variant, 0) returns it, the body key at +8). Both the
/// add-item command (fn 0x1D8E120) and the outfit request (fn 0x27743B0 -> 0x5BEF260 hands the list to the
/// resolver as property 0xA08F1B32) drop every such item whose body key is not on a list at 0x78A94E0 —
/// and the title only ever puts its two lead characters' bodies there (fn 0x2773FF0). That is why a copy
/// wore about half of its original's items (c93-48..54: 248-324 adds refused; a direct fill changed
/// nothing; 17 of 34 items; some copies were left with accessories only or no body at all). Here the body
/// key of each item is added to that list with the title's own add (fn 0x2776A40, no duplicates), under the
/// outfit lock, after checking both functions' first bytes. `REVIVED_OUTFIT_ALLOW=0` turns it off.
unsafe fn outfit_allow(items: &[[u32; 2]]) {
    static OK: OnceLock<bool> = OnceLock::new();
    static SEEN: Mutex<BTreeSet<[u32; 2]>> = Mutex::new(BTreeSet::new());
    let (find_at, add_at) = (viper_rt::link::game_addr(0x03E4_9960), viper_rt::link::game_addr(0x0277_6A40));
    let ok = *OK.get_or_init(|| {
        let (mut a, mut b) = ([0u8; 17], [0u8; 11]);
        std::env::var("REVIVED_OUTFIT_ALLOW").map_or(true, |v| v != "0")
            && super::mem::read_into(find_at, &mut a)
            && a == [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x89, 0xd6, 0x89, 0xca, 0x44, 0x89, 0xc3, 0x44, 0x89, 0xc1]
            && super::mem::read_into(add_at, &mut b)
            && b == [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20]
    });
    if !ok {
        return;
    }
    let Ok(mut seen) = SEEN.lock() else { return };
    let new: Vec<[u32; 2]> = items.iter().copied().filter(|i| !seen.contains(i)).collect();
    if new.is_empty() {
        return;
    }
    let find: extern "C" fn(u32, u32, u32) -> usize = core::mem::transmute(find_at);
    let add: extern "C" fn(u64) = core::mem::transmute(add_at);
    let lock = viper_rt::link::game_addr(g::OUTFIT_LOCK);
    let enter: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_ENTER.rva));
    let leave: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_LEAVE.rva));
    enter(lock);
    for [hash, variant] in new {
        let e = find(hash, variant, 0);
        if super::mem::ptr_ok(e) {
            let before = super::mem::read::<u32>(viper_rt::link::game_addr(0x078A_94DC));
            add(super::mem::read::<u64>(e + 8));
            if super::mem::read::<u32>(viper_rt::link::game_addr(0x078A_94DC)) != before {
                OUTFIT_BODIES_ALLOWED.fetch_add(1, Relaxed);
            }
            OUTFIT_ITEMS_BOUND.fetch_add(1, Relaxed);
        }
        seen.insert([hash, variant]);
    }
    leave(lock);
}
/// A115: a short fingerprint of an outfit's item list.
pub(super) fn outfit_fold(items: &[[u32; 2]]) -> u32 {
    items.iter().fold(items.len() as u32, |a, [h, v]| a.rotate_left(5) ^ h ^ v.rotate_left(13))
}
/// A115: outfits the host sent again because the ped's clothes changed, and copies dressed anew for one.
pub(super) static OUTFITS_RESENT: AtomicU64 = AtomicU64::new(0);
/// A123: remote players' bodies dressed anew for a changed outfit list, and extra outfit assets (bags) applied.
pub(super) static BODIES_REDRESSED: AtomicU64 = AtomicU64::new(0);
/// A123: a body that should hold nothing still held a weapon: asked again.
pub(super) static UNARM_RETRIES: AtomicU64 = AtomicU64::new(0);
/// A123: deadly bullets fired at copies whose original is dead and that have no health component.
pub(super) static COPY_DEATH_SHOTS: AtomicU64 = AtomicU64::new(0);
pub(super) static BODY_EXTRAS_APPLIED: AtomicU64 = AtomicU64::new(0);
/// A126: outfit captures not made because the ped was gone from the pool or had no clothing component.
pub(super) static OUTFIT_CAPTURES_SKIPPED: AtomicU64 = AtomicU64::new(0);
/// A125: a passenger's own car given up once its body sat in the driver's car.
pub(super) static PASSENGER_CARS_DROPPED: AtomicU64 = AtomicU64::new(0);
/// A125: 1 once a passenger has ridden in another player's car (or ours) here.
/// See `seat_passenger` (natives looked up by the caller).
fn seat_passenger_with(natives: (Option<usize>, Option<usize>), body: usize, car: usize, seat: u8) -> bool {
    let (Some(n_free), Some(n_into)) = natives else {
        return false;
    };
    crumb("passenger-seat");
    // SAFETY: a live body and car (checked by the caller this tick); natives take their handles.
    unsafe {
        let hc = Handle(engine::script_handle(car));
        let max = cmd::call(&g::GET_VEHICLE_MAX_PASSENGERS, Args::new().handle(hc), 1).i32().clamp(0, 15);
        let free = |s: i32| s >= 0 && s < max && cmd::invoke(n_free, Args::new().handle(hc).i32(s), 1).bool();
        let wanted = seat as i32 - 2;
        let Some(s) = (if free(wanted) { Some(wanted) } else { (0..max).find(|s| free(*s)) }) else {
            PASSENGER_NO_SEAT.fetch_add(1, Relaxed);
            crumb("passenger-seat-none");
            return false;
        };
        if s != wanted {
            PASSENGER_SEAT_MOVED.fetch_add(1, Relaxed);
        }
        cmd::invoke(n_into, Args::new().handle(Handle(engine::script_handle(body))).handle(hc).i32(s), 0);
        *PASSENGER_LAST.lock().unwrap_or_else(|e| e.into_inner()) = format!("sent {seat} -> seat {s} of {max}");
        crumb("passenger-seated");
        engine::ped_vehicle(body) == Some(car)
    }
}

pub(super) static PASSENGERS_SHARED: AtomicU64 = AtomicU64::new(0);
/// 0.0.83: passengers put in another free seat (theirs was taken or doesn't exist here), and ones with no free seat.
pub(super) static PASSENGER_SEAT_MOVED: AtomicU64 = AtomicU64::new(0);
pub(super) static PASSENGER_NO_SEAT: AtomicU64 = AtomicU64::new(0);
/// 0.0.83: the last passenger seating, for the 5 s report.
pub(super) static PASSENGER_LAST: Mutex<String> = Mutex::new(String::new());
/// `REVIVED_BODY_REFS=1` turns the extra outfit asset on players' bodies on. Off since 0.0.72: c93-102-play,
/// the first time a player carried the stash bag with it on: the body went from 48 items to 0 and the bag's
/// asset was all that was drawn (the tester: "people are invisible when holding bags"; both screens showed
/// the other player as a floating bag). Applying an asset replaces what the body wears, as it does on NPC
/// copies; a bag on a dressed body needs another way.
fn body_refs_on() -> bool {
    body_ref_mode() != 0
}
/// How a player's extra outfit asset (the stash bag) gets onto that player's body here: 0 not at all; 1 the
/// asset applied to the dressed body (0.0.69 to 0.0.71: the body became the bag); 2 the same with the apply
/// command's last argument true; 3 the asset is streamed first and its reference is then written into the
/// outfit the body's items go into, the way the title's own capture of a ped holds both.
/// `REVIVED_BODY_REFS=<mode>`; the test command `bodyref` overrides it. Mode 2 is the default since 0.0.73:
/// c93-106-dry, shot bag2: the other player's body, dressed as before, with the bag on its back and the red
/// strap across its chest; mode 3 (shot bag3) drew no bag.
pub(super) fn body_ref_mode() -> u8 {
    static ENV: OnceLock<u8> = OnceLock::new();
    match BODY_REF_TEST.load(Relaxed) {
        0xff => *ENV.get_or_init(|| std::env::var("REVIVED_BODY_REFS").ok().and_then(|v| v.trim().parse().ok()).filter(|m| *m <= 3).unwrap_or(2)),
        m => m,
    }
}
pub(super) static BODY_REF_TEST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0xff);
/// Test: a reference added to every player's list as if they carried the bag.
pub(super) static BODY_REF_INJECT: Mutex<Option<[u32; 3]>> = Mutex::new(None);
/// Outfit assets streamed and loaded here (mode 3 writes only those into an outfit).
pub(super) static BODY_REFS_LOADED: Mutex<Vec<[u32; 3]>> = Mutex::new(Vec::new());
/// What happened to players' extra outfit assets, for the recorder (kept short).
pub(super) static BODY_REF_NOTE: Mutex<String> = Mutex::new(String::new());
fn body_ref_note(s: String) {
    if let Ok(mut n) = BODY_REF_NOTE.lock() {
        if n.len() < 1500 {
            n.push_str(&s);
            n.push(' ');
        }
    }
}
/// A player's outfit list as the body is dressed from it (with the test's injected reference).
pub(super) fn body_list(id: u8) -> Option<Vec<[u32; 2]>> {
    let items = super::REMOTE_OUTFITS.lock().ok().and_then(|m| m.get(&id).cloned()).filter(|i| !i.is_empty())?;
    match BODY_REF_INJECT.lock().ok().and_then(|g| *g) {
        Some(r) => {
            let (pairs, scale, mut refs) = outfit_unpack(&items);
            if !refs.contains(&r) {
                refs.push(r);
            }
            Some(outfit_pack(pairs.to_vec(), scale, &refs))
        }
        None => Some(items),
    }
}
pub(super) static OUTFITS_REDRESSED: AtomicU64 = AtomicU64::new(0);
/// A115: body keys added to the title's list by `outfit_allow`, and distinct items that carried one.
pub(super) static OUTFIT_BODIES_ALLOWED: AtomicU64 = AtomicU64::new(0);
pub(super) static OUTFIT_ITEMS_BOUND: AtomicU64 = AtomicU64::new(0);
/// A115: writes `items` into outfit `h` directly: the pool entry keeps `u32 capacity` at +0x48, `u32 count`
/// at +0x4C and a pointer to `[hash, variant]` pairs at +0x50; the title's own append (fn 0x1D8E120 from
/// 0x1D8E276) grows the array with its allocator (fn 0x4D9C140(4, bytes)), copies, frees the old one (fn
/// 0x4D9C130) and writes the pair. Done here under the outfit pool's lock, with those two functions, after
/// checking the title's bytes at both call sites. False (nothing written) if anything doesn't match.
unsafe fn outfit_fill(h: u32, items: &[[u32; 2]]) -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    static ON: OnceLock<bool> = OnceLock::new();
    let (grow_at, free_at) = (viper_rt::link::game_addr(0x01D8_E276), viper_rt::link::game_addr(0x01D8_E2B6));
    let ok = *OK.get_or_init(|| {
        let (mut a, mut b) = ([0u8; 27], [0u8; 5]);
        super::mem::read_into(grow_at, &mut a)
            && a == [0x8b, 0x47, 0x4c, 0x8d, 0x68, 0x01, 0x39, 0x6f, 0x48, 0x73, 0x49, 0x89, 0xea, 0xb9, 0x04, 0x00, 0x00, 0x00, 0x48, 0xc1, 0xe2, 0x03, 0xe8, 0xaf, 0xde, 0x00, 0x03]
            && super::mem::read_into(free_at, &mut b)
            && b == [0xe8, 0x75, 0xde, 0x00, 0x03]
    });
    // Off unless REVIVED_OUTFIT_FILL=1: c93-49 showed the same result as the add-item command (a copy keeps
    // about half of its original's items either way: the model's own items do not take), so the direct write
    // buys nothing yet.
    if !ok || items.is_empty() || items.len() > 255 || !*ON.get_or_init(|| std::env::var("REVIVED_OUTFIT_FILL").is_ok_and(|v| v == "1")) {
        return false;
    }
    let alloc: extern "C" fn(u32, usize) -> usize = core::mem::transmute(viper_rt::link::game_addr(0x04D9_C140));
    let free: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(0x04D9_C130));
    let lock = viper_rt::link::game_addr(g::OUTFIT_LOCK);
    let enter: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_ENTER.rva));
    let leave: extern "C" fn(usize) = core::mem::transmute(viper_rt::link::game_addr(g::LOCK_LEAVE.rva));
    let lookup: extern "C" fn(u32) -> usize = core::mem::transmute(viper_rt::link::game_addr(g::OUTFIT_LOOKUP.rva));
    enter(lock);
    let e = lookup(h);
    let mut done = false;
    if super::mem::ptr_ok(e) {
        let n = items.len() as u32;
        let mut buf = super::mem::read::<usize>(e + 0x50);
        if super::mem::read::<u32>(e + 0x48) < n || !super::mem::ptr_ok(buf) {
            let new = alloc(4, items.len() * 8);
            if super::mem::ptr_ok(new) {
                core::ptr::write_unaligned((e + 0x50) as *mut usize, new);
                core::ptr::write_unaligned((e + 0x48) as *mut u32, n);
                if super::mem::ptr_ok(buf) {
                    free(buf);
                }
                buf = new;
            } else {
                buf = 0;
            }
        }
        if buf != 0 {
            for (i, [hash, variant]) in items.iter().enumerate() {
                core::ptr::write_unaligned((buf + 8 * i) as *mut u32, *hash);
                core::ptr::write_unaligned((buf + 8 * i + 4) as *mut u32, *variant);
            }
            core::ptr::write_unaligned((e + 0x4C) as *mut u32, n);
            OUTFITS_FILLED.fetch_add(1, Relaxed);
            done = true;
        }
    }
    leave(lock);
    done
}
pub(super) static OUTFITS_FILLED: AtomicU64 = AtomicU64::new(0);
/// A115: seconds an applied outfit is kept before it is released.
const OUTFIT_KEEP_S: u64 = 8;
/// A115: OUTFIT_ADD_ITEM calls that returned false while building a copy's outfit.
pub(super) static OUTFIT_ADD_REFUSED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_SCARED_BY_AIM: AtomicU64 = AtomicU64::new(0);
pub(super) static LOCAL_WANTED: AtomicU32 = AtomicU32::new(0);
pub(super) static NPC_SHOTS_SEEN: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_SHOTS_PLAYED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_SHOTS_BY_AMMO: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_COMBAT_SENT: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_COMBAT_HEARD: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_AIM_TASKS: AtomicU64 = AtomicU64::new(0);
/// A116: fire tasks given to copies, and ticks in which the title said an armed copy was firing.
pub(super) static NPC_FIRE_TASKS: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_COPY_SHOOTING_TICKS: AtomicU64 = AtomicU64::new(0);
/// Ticks in which the title said the local player was firing (proof that the per-tick query sees shots).
pub(super) static SELF_SHOOTING_TICKS: AtomicU64 = AtomicU64::new(0);
/// A116 (NativeDB 1794606036): _TASK_FORCE_FIRE_AT_ENTITY_WHILE_AIMING(ped, target entity, int ms (-1: the
/// task's default), uint firing pattern, bool), fn 0x44C5A50 -> 0x44E77E0;
/// SET_PED_CHANCE_OF_FIRING_BLANKS(ped, float, float), fn 0x4A90970 -> 0x4AA0E20 (null-checked).
const N_TASK_FORCE_FIRE_AT_ENTITY_WHILE_AIMING: u64 = 0xCE08_AD99_DBE9_13D0;
const N_SET_PED_CHANCE_OF_FIRING_BLANKS: u64 = 0x6DD4_FCE4_5896_28AC;
/// The series' burst-fire pattern name hash; this build's code uses the value 15 times.
const FIRING_PATTERN_BURST: u32 = 0xD6FF_6D61;
/// `REVIVED_NPC_FIRE_TASK=0` turns the copies' fire task off (bullets only, as up to 0.0.63).
fn npc_fire_task() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_NPC_FIRE_TASK").map_or(true, |v| v != "0"))
}
pub(super) static LAW_SENT: AtomicU64 = AtomicU64::new(0);
/// A116: what one NPC bullet aimed at the local player does (the bullet native's damage argument);
/// `REVIVED_NPC_BULLET_DAMAGE` (default 8, 0 = harmless).
fn npc_bullet_damage() -> i32 {
    static D: OnceLock<i32> = OnceLock::new();
    *D.get_or_init(|| std::env::var("REVIVED_NPC_BULLET_DAMAGE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8))
}
/// A118 (NativeDB 1794606036): TASK_WANDER_STANDARD(ped, float heading, int flags), fn 0x44CA780;
/// TASK_VEHICLE_DRIVE_WANDER(ped, vehicle, float speed, uint driving style, bool), fn 0x44C9430.
const N_TASK_WANDER_STANDARD: u64 = 0xD8B0_95E4_4463_1F88;
const N_TASK_VEHICLE_DRIVE_WANDER: u64 = 0x62CC_82FF_B7FE_BD6A;
/// The driving style the series' ambient traffic has used for "normal" (stops for lights, cars and peds).
const DRIVE_STYLE_NORMAL: u32 = 786_603;
pub(super) static HANDOVERS: AtomicU64 = AtomicU64::new(0);
/// A118: how long after we stop hosting our own NPCs and cars are kept for matching against the new host's.
const CLAIM_MS: u64 = 6000;
pub(super) static HANDBACKS: AtomicU64 = AtomicU64::new(0);
pub(super) static PEDS_CLAIMED: AtomicU64 = AtomicU64::new(0);
/// A118: per component (tasks, then `PED_COMPS` in order), tries where the nearest ped lacked it; and peds
/// that had every component once they were made a mission entity.
pub(super) static CLAIM_LACKS: [AtomicU64; 5] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
pub(super) static CLAIM_MADE_FIT: AtomicU64 = AtomicU64::new(0);
/// A118: own simplified peds replaced on their spot by the dressed copy made for them, and pairs that ended
/// without that.
pub(super) static PEDS_SWAPPED: AtomicU64 = AtomicU64::new(0);
pub(super) static PEDS_SWAP_LOST: AtomicU64 = AtomicU64::new(0);
/// A118: how far the new host's ped may be from our own ped of the same model to be taken as the same one.
const CLAIM_PED_M: f32 = 8.0;
/// A118: tries that matched no ped: none of that model left, the nearest one too far (and the sum of those
/// distances in decimetres), the nearest one without the components a copy needs.
pub(super) static CLAIM_MISS: (AtomicU64, AtomicU64, AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
pub(super) static CARS_CLAIMED: AtomicU64 = AtomicU64::new(0);
pub(super) static HANDED_REMOVED: AtomicU64 = AtomicU64::new(0);
pub(super) static HANDOVER_NOTE: Mutex<String> = Mutex::new(String::new());
/// A118: keep the copies when this game becomes the host of its area; `REVIVED_HANDOVER=0` turns it off (the
/// copies are removed and the game fills the place with its own NPCs, as before 0.0.62).
fn handover_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_HANDOVER").map_or(true, |v| v != "0"))
}
const N_SET_ENTITY_VISIBLE: u64 = 0x37B2_7ED0_E86B_4B03;
const N_SET_ENTITY_COLLISION: u64 = 0xF6BA_C473_0990_7DF6;

/// 0.0.86: slow motion while alive (focus) put back to normal speed: times, and the lowest scale seen x1000.
pub(super) static SLOWMO_RESET: AtomicU64 = AtomicU64::new(0);
/// P4.7 (0.0.87): threats on the host's peds sent (follower) and applied (host).
pub(super) static NPC_THREATS_SENT: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_THREATS_APPLIED: AtomicU64 = AtomicU64::new(0);
const N_GET_ENTITY_PLAYER_IS_FREE_AIMING_AT: u64 = 0xF47C_F152_597E_83EE;
const N_BLOCK_AMBIENT_EVENTS_THIS_FRAME: u64 = 0xBB7A_09AC_66EE_0B5D;
const N_IS_PED_IN_COMBAT: u64 = 0x9959_D871_B7A6_0E03;
const N_TASK_TURN_PED_TO_FACE_ENTITY: u64 = 0xEEAC_AC53_A52D_C2BF;
fn confront_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_CONFRONT").is_ok_and(|v| v == "1"))
}
/// 0.0.89: threats that found no body to give in to, or a ped already giving in; threats received.
pub(super) static NPC_THREATS_NO_BODY: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_THREATS_ALREADY: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_THREATS_IN: AtomicU64 = AtomicU64::new(0);
/// 0.0.89: own peds hidden near us before their delete.
pub(super) static OWN_HIDDEN: AtomicU64 = AtomicU64::new(0);
/// P4.7 (0.0.90): own store staff kept hidden under a copy, brought back when we host, and area take-overs asked.
pub(super) static SHADOWS_MADE: AtomicU64 = AtomicU64::new(0);
pub(super) static SHADOWS_BACK: AtomicU64 = AtomicU64::new(0);
pub(super) static ROB_ASKED: AtomicU64 = AtomicU64::new(0);
pub(super) static SHADOWS_STRAYED: AtomicU64 = AtomicU64::new(0);

/// P4.7 (0.0.90): `REVIVED_ROB_TAKEOVER=0` turns the store take-over (and the shadows) off.
fn rob_takeover_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_ROB_TAKEOVER").map_or(true, |v| v != "0"))
}
/// A135: copies turned to a player they tell off.
pub(super) static NPC_CONFRONTS: AtomicU64 = AtomicU64::new(0);
const N_IS_PED_IN_MELEE_COMBAT: u64 = 0xE152_AEA6_B1DF_64D3;
const N_IS_PED_SHOOTING_D: u64 = 0x32F8_0E5E_CB9E_97D7;
const N_CLEAR_PED_TASKS_D: u64 = 0xE950_0D32_1E10_C3ED;
/// 0.0.88: copies stopped because they fought here while the host's ped did not.
pub(super) static ROGUE_COPIES: AtomicU64 = AtomicU64::new(0);
fn copy_events_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_COPY_EVENTS").is_ok_and(|v| v == "1"))
}
pub(super) static SLOWMO_MIN: AtomicU64 = AtomicU64::new(1000);
fn slowmo_blocked_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_SLOWMO").map_or(true, |v| v != "1"))
}

/// A117 (0.0.86): counters for the "two clerks" work, in the 5 s report.
pub(super) static WALKERS_UNDELETABLE: AtomicU64 = AtomicU64::new(0);
pub(super) static STAFF_CLAIMED: AtomicU64 = AtomicU64::new(0);
pub(super) static STAFF_HIDDEN: AtomicU64 = AtomicU64::new(0);

/// A117: `REVIVED_CLAIM_STAFF=1` turns the same-model claim on.
fn staff_claim_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // 0.0.88: off by default. c93-120: our own store staff, made copies, kept their store's own behaviour and
    // beat and shot the client to death on its screen only (tester: "by the duplicate npcs"). `=1` turns it on.
    *ON.get_or_init(|| std::env::var("REVIVED_CLAIM_STAFF").is_ok_and(|v| v == "1"))
}
pub(super) static HIDDEN_UNDRESSED: AtomicU64 = AtomicU64::new(0);
pub(super) static NO_COLLIDE_NEAR: AtomicU64 = AtomicU64::new(0);
pub(super) static MOVE_TICKS: AtomicU64 = AtomicU64::new(0);
pub(super) static MOVE_BY_PED: AtomicU64 = AtomicU64::new(0);
pub(super) static MOVE_BY_CAR: AtomicU64 = AtomicU64::new(0);
pub(super) static MOVE_NOTE: Mutex<String> = Mutex::new(String::new());
pub(super) static MOVE_KINDS: Mutex<BTreeMap<String, u32>> = Mutex::new(BTreeMap::new());
pub(super) static NO_COLLIDE_TICKS: AtomicU64 = AtomicU64::new(0);
const N_SET_ENTITY_NO_COLLISION_ENTITY: u64 = 0x7DDC_3C72_1FC8_40F9;
pub(super) static WEATHER_SETS: AtomicU64 = AtomicU64::new(0);
pub(super) const N_GET_CURR_WEATHER_STATE: u64 = 0xCBD0_EB0D_F539_864D;
pub(super) const N_SET_CURR_WEATHER_STATE: u64 = 0x5E21_92A2_05C1_C357;
pub(super) static AMB_YIELDS: AtomicU64 = AtomicU64::new(0);
pub(super) static JOLTS_BY_CAR: AtomicU64 = AtomicU64::new(0);
pub(super) static JOLTS_BY_PED: AtomicU64 = AtomicU64::new(0);
pub(super) static JOLT_NOTE: Mutex<String> = Mutex::new(String::new());
pub(super) static JACKS_BLOCKED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_KILLS_SENT: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_KILLS_APPLIED: AtomicU64 = AtomicU64::new(0);
/// A119: hits on copies sent to the host; on the host: hits received, bullets fired for them, hits whose
/// damage the bullet did, hits whose damage was set directly, hits on a ped without health yet.
pub(super) static NPC_HITS_SENT: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_HITS_IN: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_HITS_BULLET: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_HITS_LANDED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_HITS_FORCED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_HITS_DROPPED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_HITS_BY_RECORD: AtomicU64 = AtomicU64::new(0);
/// A119 (host): of the hits on peds without health, those the title recorded as damage by a remote body.
pub(super) static NPC_HITS_RECORDED: AtomicU64 = AtomicU64::new(0);
/// HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY(entity, by, bool, bool) -> bool (fn 0x3C0D1A0 -> 0x20844C0) and
/// CLEAR_ENTITY_LAST_DAMAGE_ENTITY(entity) (fn 0x3C063A0), NativeDB 1794606036.
const N_HAS_ENTITY_BEEN_DAMAGED_BY_ENTITY: u64 = 0xEEBC_5379_8491_8413;
const N_CLEAR_ENTITY_LAST_DAMAGE_ENTITY: u64 = 0xB231_02F0_44E6_5382;
pub(super) static NPC_HIT_LAST: Mutex<String> = Mutex::new(String::new());
pub(super) static NPC_KOS_APPLIED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_KILLS_DROPPED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_KOS_COPIED: AtomicU64 = AtomicU64::new(0);
pub(super) static NPC_DOWNS_SENT: AtomicU64 = AtomicU64::new(0);
/// How long the title's knocked-out task is asked to last (ms); re-given while the host's ped stays down.
pub(super) const KO_MS: i32 = 20_000;
const N_TASK_START_SCENARIO_IN_PLACE_HASH: u64 = 0xEDD6_EAB0_ADB4_ABC9;
const N_CLEAR_PED_TASKS: u64 = 0xE950_0D32_1E10_C3ED;
pub(super) const N_TASK_KNOCKED_OUT: u64 = 0xF5B6_A5D7_06FB_D80F;
const N_CLEAR_PED_TASKS_IMMEDIATELY: u64 = 0x834C_DF67_555C_B075;
const N_IS_PED_GETTING_UP: u64 = 0x0D0F_F113_D58B_1E2A;
const N_WAS_PED_KNOCKED_OUT: u64 = 0x1531_12DE_9E89_808C;
const N_IS_PED_FATALLY_INJURED: u64 = 0xA912_A57F_27C6_BAF8;
const N_IS_PED_IN_WRITHE: u64 = 0xD918_29BF_2149_2ADE;
const N_IS_PED_RAGDOLL: u64 = 0xA7E3_A4AA_B81B_1688;
const N_GET_VEHICLE_PED_IS_ENTERING: u64 = 0x27C8_5A03_06D9_6E51;
const N_GET_SEAT_PED_IS_TRYING_TO_ENTER: u64 = 0x29BE_432D_90B3_7A53;
const N_GET_SEAT_PED_IS_USING: u64 = 0xDDD5_FF1A_B189_34A8;
const N_IS_VEHICLE_SEAT_FREE: u64 = 0x355B_131B_1FAD_3E4E;
const N_SET_PED_INTO_VEHICLE: u64 = 0x61E3_F9C2_08A4_F29D;
const N_TASK_ENTER_VEHICLE: u64 = 0xB92F_6357_3DF1_AF55;

/// A114: the title's vehicle part queries and setters (handlers read from 1.0.2.1; the door and tyre ones
/// look the part's component up and return on a miss).
#[derive(Clone, Copy)]
pub(super) struct VehNatives {
    door_open: usize,
    door_broken: usize,
    set_open: usize,
    set_shut: usize,
    set_broken: usize,
    tyre_burst: usize,
    set_tyre: usize,
    window_ok: usize,
    window_remove: usize,
    body: usize,
    engine: usize,
    set_body: usize,
    set_engine: usize,
    fixed: usize,
}
/// An undamaged vehicle with everything shut.
pub(super) const VEH_PRISTINE: [u8; 6] = [0, 0, 0, 0, 250, 250];
impl VehNatives {
    fn get(w: &mut World) -> Option<Self> {
        Some(Self {
            door_open: w.native(0xC385_6EF8_851E_6EEB)?,
            door_broken: w.native(0xFD52_CBFD_1686_44A9)?,
            set_open: w.native(0x5B98_DBED_AAF3_1C6D)?,
            set_shut: w.native(0xE02F_15F6_95C3_DB46)?,
            set_broken: w.native(0x5E39_287F_6999_30DF)?,
            tyre_burst: w.native(0x0522_993D_5719_2214)?,
            set_tyre: w.native(0x7EBE_F0D1_E7E8_8C8D)?,
            window_ok: w.native(0xC1FA_4ED3_F186_EF59)?,
            window_remove: w.native(0xEA0D_220E_8BA0_EA5D)?,
            body: w.native(0x81CC_3E91_BDEE_C47A)?,
            engine: w.native(0xBC4D_DF7E_6F24_0053)?,
            set_body: w.native(0x0D73_985F_AA33_551B)?,
            set_engine: w.native(0x74B9_AB10_7423_A466)?,
            fixed: w.native(0x562E_51A9_867E_ED7D)?,
        })
    }
    /// [doors fully open, doors broken off, tyres burst, windows gone, body health x 250, engine health x 250 (the title's are 0..1)];
    /// bit = door / wheel / window index.
    pub(super) unsafe fn read(&self, car: usize) -> [u8; 6] {
        let h = Handle(engine::script_handle(car));
        let mut b = [0u8; 6];
        let hp = |n: usize| {
            let v = cmd::invoke(n, Args::new().handle(h), 1).f32();
            // 1.0.2.1: body and engine health run 0..1 (GET_VEHICLE_BODY_HEALTH fn 0x1A9C9C0 and
            // GET_VEHICLE_ENGINE_HEALTH fn 0x1733D60 return 1.0 minus the damage attribute; the setters fn
            // 0x4A9EE20 / 0x4A9D900 store 1.0 minus the value). 0.0.61 took them for 0..1000: every car read
            // 0 and every copy was set to health 0 (the tester saw all cars smashed on the client).
            if v.is_finite() { (v.clamp(0.0, 1.0) * 250.0).round() as u8 } else { 250 }
        };
        b[4] = hp(self.body);
        b[5] = hp(self.engine);
        for i in 0..6 {
            if cmd::invoke(self.door_open, Args::new().handle(h).i32(i), 1).bool() {
                b[0] |= 1 << i;
            }
            if cmd::invoke(self.door_broken, Args::new().handle(h).i32(i), 1).bool() {
                b[1] |= 1 << i;
            }
            if cmd::invoke(self.tyre_burst, Args::new().handle(h).i32(i).bool(false), 1).bool() {
                b[2] |= 1 << i;
            }
            if !cmd::invoke(self.window_ok, Args::new().handle(h).i32(i), 1).bool() {
                b[3] |= 1 << i;
            }
        }
        b
    }
    /// Applies the parts that differ between `have` and `want`.
    pub(super) unsafe fn apply(&self, car: usize, have: [u8; 6], want: [u8; 6]) {
        let h = Handle(engine::script_handle(car));
        // Repaired on the other side (it was damaged, now nothing is): the title's own repair.
        if want == VEH_PRISTINE && have != VEH_PRISTINE {
            cmd::invoke(self.fixed, Args::new().handle(h), 0);
            return;
        }
        if want[4].abs_diff(have[4]) >= 8 {
            cmd::invoke(self.set_body, Args::new().handle(h).f32(want[4] as f32 / 250.0), 0);
        }
        if want[5].abs_diff(have[5]) >= 8 {
            cmd::invoke(self.set_engine, Args::new().handle(h).f32(want[5] as f32 / 250.0), 0);
        }
        for i in 0..6 {
            let bit = 1u8 << i;
            if want[1] & bit != 0 && have[1] & bit == 0 {
                cmd::invoke(self.set_broken, Args::new().handle(h).i32(i as i32).bool(true), 0);
            } else if (want[0] ^ have[0]) & bit != 0 && want[1] & bit == 0 {
                if want[0] & bit != 0 {
                    cmd::invoke(self.set_open, Args::new().handle(h).i32(i as i32).bool(false).bool(false), 0);
                } else {
                    cmd::invoke(self.set_shut, Args::new().handle(h).i32(i as i32).bool(false), 0);
                }
            }
            if want[2] & bit != 0 && have[2] & bit == 0 {
                cmd::invoke(self.set_tyre, Args::new().handle(h).i32(i as i32).bool(false).f32(1000.0), 0);
            }
            if want[3] & bit != 0 && have[3] & bit == 0 {
                cmd::invoke(self.window_remove, Args::new().handle(h).i32(i as i32), 0);
            }
        }
    }
}
/// A114: the appearance component of a vehicle (1.0.2.1): the title's lookup by entity id (fn 0x4E68150,
/// component 0x1E of vehicle entities), as _APPLY_VEHICLE_PRESET_BY_HASH's worker (fn 0x3815BE0) uses it.
unsafe fn veh_look_comp(veh: usize) -> Option<usize> {
    static OK: OnceLock<bool> = OnceLock::new();
    let at = viper_rt::link::game_addr(0x04E6_8150);
    let ok = *OK.get_or_init(|| {
        let mut a = [0u8; 14];
        super::mem::read_into(at, &mut a) && a == [0x89, 0xC8, 0x25, 0x00, 0x00, 0x3E, 0x00, 0x3D, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3A]
    });
    if !ok || engine::Pool::Vehicles.slot_of(veh).is_none() {
        return None;
    }
    let comp = core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(at)(engine::entity_id(veh));
    super::mem::ptr_ok(comp).then_some(comp)
}

/// A114: a vehicle's preset hash: its variant, paint and fitted parts in one (the title keeps it at appearance
/// component +0x2E4, written by fn 0x3D45450 when a preset is applied; every vehicle the title makes gets one
/// from fn 0x3303F0). 0 = none or not readable.
pub(crate) fn veh_preset(veh: usize) -> u32 {
    // SAFETY: a live vehicle (checked), a component pointer the title's own lookup returned.
    unsafe { veh_look_comp(veh).map_or(0, |c| super::mem::read::<u32>(c + 0x2E4)) }
}

/// A114: the hashes of the parts fitted to a vehicle (appearance component +0x304 count, +0x308 pointers to
/// items with their hash at +0x20), for comparing a copy with its original.
pub(super) fn veh_items(veh: usize) -> Vec<u32> {
    // SAFETY: as `veh_preset`; every pointer is checked before it is read.
    unsafe {
        let Some(c) = veh_look_comp(veh) else { return Vec::new() };
        let n = super::mem::read::<u32>(c + 0x304).min(revived_proto::MAX_LOOK as u32) as usize;
        let list = super::mem::read::<usize>(c + 0x308);
        if n == 0 || !super::mem::ptr_ok(list) {
            return Vec::new();
        }
        let mut v: Vec<u32> = (0..n)
            .filter_map(|i| Some(super::mem::read::<usize>(list + 8 * i)).filter(|p| super::mem::ptr_ok(*p)).map(|p| super::mem::read::<u32>(p + 0x20)))
            .collect();
        v.sort_unstable();
        v
    }
}

/// A114: one number for a list of item hashes (sorted), to tell two lists apart.
pub(super) fn look_fold(items: &[u32]) -> u32 {
    items.iter().fold(items.len() as u32, |a, h| a.rotate_left(5) ^ h)
}
/// A114: the title's "add item to vehicle" and "remove item from vehicle" natives, by item hash (workers fn
/// 0x3D1E490 and fn 0x3D1E200, the two calls its own preset code makes for each part).
const N_VEHICLE_ADD_ITEM: u64 = 0xF8D9_720A_B963_3C40;
const N_VEHICLE_REMOVE_ITEM: u64 = 0xBAF4_5734_DD93_7C4E;
pub(super) static VEH_LOOKS_SENT: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_LOOK_CALLS: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_LOOKS_GIVEN_UP: AtomicU64 = AtomicU64::new(0);

/// A114: a preset hash in the two quaternion slots a yaw never uses (low and high 16 bits as whole numbers).
fn veh_preset_pack(q: [f32; 4], preset: u32) -> [f32; 4] {
    [(preset & 0xffff) as f32, (preset >> 16) as f32, q[2], q[3]]
}

/// A114: takes the preset out of a vehicle entity and leaves a plain yaw quaternion. 0 = none sent.
fn veh_preset_unpack(e: &mut revived_proto::AmbientEntity) -> u32 {
    let ok = |v: f32| v.is_finite() && (0.0..=65535.0).contains(&v) && v.fract() == 0.0;
    let preset = if ok(e.rot[0]) && ok(e.rot[1]) { e.rot[0] as u32 | (e.rot[1] as u32) << 16 } else { 0 };
    e.rot[0] = 0.0;
    e.rot[1] = 0.0;
    preset
}
const N_APPLY_VEHICLE_PRESET_BY_HASH: u64 = 0x6641_A3E9_5C5A_9BCF;
pub(super) static VEH_PRESETS_APPLIED: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_PRESETS_REFUSED: AtomicU64 = AtomicU64::new(0);

impl World {
    /// A114: gives our copies of the host's vehicles and of the other players' cars the look they have
    /// there: the title's own "apply preset" on a copy whose preset differs. Up to 3 copies per pass (twice a
    /// second), each at most 3 times: a preset that is not for the copy's model (a stand-in model) is refused
    /// by the title, which then uses the model's default. `REVIVED_VEH_PRESET=0` turns it off.
    fn veh_preset_tick(&mut self) {
        static ON: OnceLock<bool> = OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("REVIVED_VEH_PRESET").map_or(true, |v| v != "0")) {
            return;
        }
        if self.veh_preset_at.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.veh_preset_at = Some(Instant::now());
        let Some(n) = self.native(N_APPLY_VEHICLE_PRESET_BY_HASH) else { return };
        self.veh_preset_want.retain(|k, _| self.amb_cars.contains_key(k) || self.amb_parked.contains_key(k));
        self.car_preset_want.retain(|id, _| self.cars.contains_key(id));
        self.veh_preset_tried.retain(|c, _| engine::Pool::Vehicles.slot_of(*c).is_some());
        let todo: Vec<(usize, u32)> = self
            .amb_cars
            .iter()
            .chain(self.amb_parked.iter())
            .filter(|(_, (c, _, _))| c.live() && c.settled_for(1500))
            .filter_map(|(k, (c, _, _))| self.veh_preset_want.get(k).map(|p| (c.ptr, *p)))
            .chain(self.cars.iter().filter(|(_, c)| c.live() && c.settled_for(1500)).filter_map(|(id, c)| self.car_preset_want.get(id).map(|p| (c.ptr, *p))))
            // A copy whose part list has arrived is dressed from that list alone (a preset is a named list).
            .filter(|(car, _)| !self.veh_look_tried.contains_key(car))
            .collect();
        // The parts themselves: what the host (or the car's player) has fitted goes on our copy, and what our
        // copy has beyond that comes off, with the title's own add and remove calls; at most 40 calls per pass,
        // a copy is worked on at most 4 times, 2 s apart (parts can depend on one another).
        if let Ok(mut q) = super::VEHICLE_LOOK_IN.lock() {
            for (id, key, mut items) in q.drain(..) {
                items.sort_unstable();
                self.veh_look_want.insert((id, key), items);
            }
        }
        if self.veh_look_want.len() > 500 {
            self.veh_look_want.retain(|(id, k), _| if *id == 0 { self.amb_cars.contains_key(k) || self.amb_parked.contains_key(k) } else { self.cars.contains_key(id) });
        }
        self.veh_look_tried.retain(|c, _| engine::Pool::Vehicles.slot_of(*c).is_some());
        if let (Some(n_add), Some(n_remove)) = (self.native(N_VEHICLE_ADD_ITEM), self.native(N_VEHICLE_REMOVE_ITEM)) {
            let copies: Vec<(usize, (u8, u16))> = self
                .amb_cars
                .iter()
                .chain(self.amb_parked.iter())
                .filter(|(_, (c, _, _))| c.live() && c.settled_for(1500))
                .map(|(k, (c, _, _))| (c.ptr, (0u8, *k)))
                .chain(self.cars.iter().filter(|(_, c)| c.live() && c.settled_for(1500)).map(|(id, c)| (c.ptr, (*id, 0u16))))
                .collect();
            let mut calls = 0;
            for (car, who) in copies {
                if calls >= 40 {
                    break;
                }
                let Some(want) = self.veh_look_want.get(&who) else { continue };
                let have = veh_items(car);
                if have == *want {
                    continue;
                }
                let fold = look_fold(want);
                let tried = self.veh_look_tried.entry(car).or_insert((fold, Instant::now() - Duration::from_secs(10), 0));
                if tried.0 != fold {
                    *tried = (fold, Instant::now() - Duration::from_secs(10), 0);
                }
                if tried.2 >= 4 || tried.1.elapsed() < Duration::from_secs(2) {
                    continue;
                }
                if tried.2 == 3 {
                    VEH_LOOKS_GIVEN_UP.fetch_add(1, Relaxed);
                }
                *tried = (fold, Instant::now(), tried.2 + 1);
                let h = Handle(unsafe { engine::script_handle(car) });
                // SAFETY: a live, settled vehicle; both natives take (vehicle, item hash) and look the item up
                // themselves (an unknown hash does nothing).
                unsafe {
                    for item in have.iter().filter(|i| want.binary_search(i).is_err()) {
                        cmd::invoke(n_remove, Args::new().handle(h).u32(*item), 0);
                        calls += 1;
                    }
                    for item in want.iter().filter(|i| have.binary_search(i).is_err()) {
                        cmd::invoke(n_add, Args::new().handle(h).u32(*item), 0);
                        calls += 1;
                    }
                }
            }
            VEH_LOOK_CALLS.fetch_add(calls, Relaxed);
        }
        let mut done = 0;
        for (car, want) in todo {
            if done >= 3 {
                break;
            }
            if veh_preset(car) == want {
                continue;
            }
            let tried = self.veh_preset_tried.entry(car).or_insert((want, Instant::now() - Duration::from_secs(10), 0));
            if tried.0 != want {
                *tried = (want, Instant::now() - Duration::from_secs(10), 0);
            }
            if tried.2 >= 3 || tried.1.elapsed() < Duration::from_secs(2) {
                continue;
            }
            if tried.2 == 2 {
                VEH_PRESETS_REFUSED.fetch_add(1, Relaxed);
            }
            *tried = (want, Instant::now(), tried.2 + 1);
            // SAFETY: a live, settled vehicle; the native as the title declares it (vehicle, preset hash).
            unsafe { cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(car))).u32(want), 0) };
            VEH_PRESETS_APPLIED.fetch_add(1, Relaxed);
            done += 1;
        }
    }
}

pub(super) static VEH_STATUS_SENT: AtomicU64 = AtomicU64::new(0);
pub(super) static VEH_STATUS_APPLIED: AtomicU64 = AtomicU64::new(0);

/// A ped's task list, read from the title (1.0.2.1): the title's GET_IS_TASK_ACTIVE (fn 0x44BEC30) looks
/// the ped's component 0x46 up by entity id (fn 0x4DA10F0) and searches the task summary at component
/// +0x350 (fn 0x4E92640): up to 26 `u32` entries, count at +0x68; an entry is `type << 16 | tree << 12 |
/// level << 8 | ..`, and it is the tree's running task when `level` equals the byte at +0x78 + tree.
/// Returns (task type, tree, level, running).
pub(super) unsafe fn ped_task_list(ped: usize) -> Vec<(u16, u8, u8, bool)> {
    static OK: OnceLock<bool> = OnceLock::new();
    let at = viper_rt::link::game_addr(0x04DA_10F0);
    let ok = *OK.get_or_init(|| {
        let (mut a, mut b) = ([0u8; 14], [0u8; 3]);
        super::mem::read_into(at, &mut a)
            && a == [0x89, 0xC8, 0x25, 0x00, 0x00, 0x3E, 0x00, 0x3D, 0x00, 0x00, 0x06, 0x00, 0x75, 0x3A]
            && super::mem::read_into(at + 0x22, &mut b)
            && b == [0x83, 0xC1, 0x46]
    });
    if !ok {
        return Vec::new();
    }
    let comp = core::mem::transmute::<usize, extern "C" fn(u32) -> usize>(at)(engine::entity_id(ped));
    PED_TASK_COMP.store(if super::mem::ptr_ok(comp) { comp as u64 } else { 0 }, Relaxed);
    if !super::mem::ptr_ok(comp) {
        return Vec::new();
    }
    let tm = comp + 0x350;
    let n = super::mem::read::<i32>(tm + 0x68).clamp(0, 26) as usize;
    (0..n)
        .map(|i| {
            let e = super::mem::read::<u32>(tm + 4 * i);
            let (tree, lvl) = (((e >> 12) & 0xf) as u8, ((e >> 8) & 0xf) as u8);
            ((e >> 16) as u16, tree, lvl, super::mem::read::<u8>(tm + 0x78 + tree as usize) == lvl)
        })
        .collect()
}
const N_IS_PED_USING_ANY_SCENARIO: u64 = 0x7F07_AEBC_A854_B5CF;
const N_GET_SCENARIO_POINT_TYPE_PED_IS_USING: u64 = 0xAA78_625D_D2FA_8E44;
const N_IS_PED_ACTIVE_IN_SCENARIO: u64 = 0x7D37_D33C_55EC_A06B;
pub(super) const N_IS_PED_COWERING: u64 = 0x0A8F_E2EB_4F79_373F;
pub(super) const N_TASK_COWER: u64 = 0x716F_71EA_C14E_0161;
pub(super) const N_TASK_HANDS_UP: u64 = 0x8658_06EF_0D15_4CE6;
/// (victim, attacker, int, 5 bools): gives the victim the title's intimidated task (type 366) towards the
/// attacker; refuses a dying attacker (fn 0x44E3D10).
pub(super) const N_TASK_INTIMIDATED: u64 = 0xE88E_5D77_6CC5_33E5;
pub(super) const N_IS_PED_INTIMIDATED: u64 = 0x47C1_D415_A888_64AA;
pub(super) const TASK_TYPE_COWER: u16 = 130;
pub(super) const TASK_TYPE_INTIMIDATED: u16 = 366;
/// How a copy whose original is intimidated is made to show it: 0 the intimidated task towards the nearest
/// player (the default), 1 the hands-up task, 2 the cower task. `reactmode` sets it in a test.
pub(super) static SURRENDER_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Copies given the intimidated (or hands-up) task because their original is intimidated.
pub(super) static NPC_SURRENDERS: AtomicU64 = AtomicU64::new(0);
/// Times a copy did not have the intimidated task 2 s after it was given.
pub(super) static INTIM_MISSES: AtomicU64 = AtomicU64::new(0);
/// A123: copies told to cower because their original does.
pub(super) static NPC_COWERS: AtomicU64 = AtomicU64::new(0);
const N_PED_HAS_USE_SCENARIO_TASK: u64 = 0x3786_3328_D6A1_C331;
const N_PED_IS_IN_SCENARIO_BASE: u64 = 0x7648_196A_FD14_44C6;
const N_IS_PED_RUNNING_MOBILE_PHONE_TASK: u64 = 0x7D0D_A88A_D501_AD08;
const N_IS_PED_RUNNING_TASK_ITEM_INTERACTION: u64 = 0x0742_F412_1381_B7F0;
const N_GET_ITEM_INTERACTION_ITEM_ID: u64 = 0x442F_F77C_7FBB_DA3B;
const N_GET_ITEM_INTERACTION_STATE: u64 = 0x390A_1492_955C_235D;
const N_GET_PED_GROUP_INDEX: u64 = 0x4B18_598A_0E9D_1ECC;
const N_IS_PED_IN_GROUP: u64 = 0x2B53_008B_A76E_353A;
const N_IS_PED_IN_ANY_CONVERSATION: u64 = 0xEE26_3907_AB4E_780E;
const N_GET_FIRST_ENTITY_PED_IS_CARRYING: u64 = 0xB0D3_D669_27F9_32D5;
const N_GET_PED_DESIRED_MOVE_BLEND_RATIO: u64 = 0x357A_EC12_7AE8_2B59;
const N_IS_PED_STILL: u64 = 0x1070_FE7F_53D6_DAC1;
const N_IS_PED_WALKING: u64 = 0xD464_F8E5_21B3_E7B4;
const N_IS_PED_RUNNING: u64 = 0xE890_D75D_3AD7_9003;

/// Cars to delete once they are old enough (see `Car::old_enough`): (vehicle, when it was made).
static CAR_GRAVE: Mutex<Vec<(usize, u32, Instant, Option<Instant>)>> = Mutex::new(Vec::new());
pub(super) static UNSETTLED_TICKS: AtomicU64 = AtomicU64::new(0);
pub(super) static GRAVE_LEFT: AtomicU64 = AtomicU64::new(0);
pub(super) static GRAVE_DELETED: AtomicU64 = AtomicU64::new(0);
fn bury_cars() {
    let Ok(mut g) = CAR_GRAVE.lock() else { return };
    g.retain_mut(|(ptr, slot, born, settled)| {
        if engine::Pool::Vehicles.slot_of(*ptr) != Some(*slot) {
            return false;
        }
        if settled.is_none() {
            // SAFETY: the slot still holds this very vehicle.
            let phys = unsafe { super::mem::read::<usize>(*ptr + g::entity::PHYSICS_INST) != 0 };
            if phys && born.elapsed() >= Duration::from_millis(150) {
                unsafe { veh_pending_drop(*ptr) }; // no-op when its record already finished it
            }
            if phys && unsafe { !world_pending(*ptr) } {
                *settled = Some(Instant::now());
            } else if born.elapsed() > Duration::from_secs(180) {
                GRAVE_LEFT.fetch_add(1, Relaxed);
                return false; // never finished registering: left where it is rather than deleted
            }
        }
        let ready = settled.is_some_and(|t| t.elapsed() >= Duration::from_millis(2000));
        if !ready || born.elapsed() < Duration::from_millis(g::vehicle_params::KEEP_MS + 2000) {
            return true;
        }
        unsafe { release_and_delete(*ptr) };
        GRAVE_DELETED.fetch_add(1, Relaxed);
        false
    });
}

/// Crash breadcrumb: the step the game thread is in, shown in the 5 s status line (which another thread
/// keeps writing after the game thread stops), so a crash names the step it happened in.
pub(super) static CRUMB: Mutex<String> = Mutex::new(String::new());
pub(super) fn crumb(step: &str) {
    if let Ok(mut c) = CRUMB.lock() {
        c.clear();
        c.push_str(step);
    }
}

/// A105: a shot's direction: from the shooter's chest to the point 60 m along the camera's view (so the
/// other side's bullet ends where the crosshair was); the body's heading, flat, only without a camera.
pub(super) fn shot_dir(at: Vec3, heading: f32, cam: Option<([f64; 3], [f32; 3])>) -> [f32; 3] {
    match cam {
        Some((c, f)) => {
            let d = [
                (c[0] + f[0] as f64 * 60.0 - at.x as f64) as f32,
                (c[1] + f[1] as f64 * 60.0 - at.y as f64) as f32,
                (c[2] + f[2] as f64 * 60.0 - (at.z as f64 + 0.6)) as f32,
            ];
            let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-3);
            [d[0] / len, d[1] / len, d[2] / len]
        }
        None => [-heading.sin(), heading.cos(), 0.0],
    }
}
pub(super) static LAST_SHOT_SEEN: Mutex<String> = Mutex::new(String::new());

/// A102: state flag bits used until the protocol names them (B116).
use super::{FLAG_CLIMBING, FLAG_CROUCHING};
const N_IS_PED_JUMPING: u64 = 0xFF5F_4068_3125_43A6;
const N_IS_PED_CLIMBING: u64 = 0xB740_19DC_AC17_34B0;
const N_IS_PED_VAULTING: u64 = 0x0A8C_F4A1_EE83_8F2E;
const N_IS_PED_DUCKING: u64 = 0x4A3A_1814_99F7_9EF6;
pub(super) const N_TASK_JUMP: u64 = 0xFB1F_984E_F51B_F79E;
pub(super) const N_TASK_CLIMB: u64 = 0xBCAE_ED0E_7626_033D;
const N_TASK_DUCK: u64 = 0x6794_53DC_5EB4_A040;

/// A101: parked cars are part of ambient sync (`REVIVED_AMBIENT_PARKED=0` turns that off). The flag bit is
/// ours until the protocol names it (B116).
const AMB_PARKED: u8 = 1 << 6;
fn ambient_parked_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_AMBIENT_PARKED").map_or(true, |v| v != "0"))
}

/// A100: follow the server's game clock (`REVIVED_CLOCK_SYNC=0` turns it off).
fn clock_sync_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_CLOCK_SYNC").map_or(true, |v| v != "0"))
}
pub(super) static CLOCK_SETS: AtomicU64 = AtomicU64::new(0);
/// (last event value, when it came, real seconds per game minute as measured between events)
static CLOCK_BASE: Mutex<Option<(u64, Instant, f64)>> = Mutex::new(None);

/// A100: what the server's clock reads now (minutes since midnight), run on from its last event.
pub(super) fn server_minutes() -> Option<f64> {
    let b = (*CLOCK_BASE.lock().ok()?)?;
    Some((((b.0 & 0xffff) as f64) + b.1.elapsed().as_secs_f64() / b.2).rem_euclid(1440.0))
}

impl World {
    /// A100: keeps the title's clock within a minute of the server's. The server sends its clock every
    /// 30 s; between two events we learn its rate and run it on, so the title's own rate doesn't matter.
    fn clock_sync(&mut self) {
        if !clock_sync_on() {
            return;
        }
        let v = super::SERVER_CLOCK.load(Relaxed);
        if v == 0 {
            return;
        }
        if let Ok(mut base) = CLOCK_BASE.lock() {
            match *base {
                Some((old, at, rate)) if old != v => {
                    let gone = ((v & 0xffff) as f64 - (old & 0xffff) as f64).rem_euclid(1440.0);
                    let secs = at.elapsed().as_secs_f64();
                    let rate = if gone >= 1.0 && secs > 5.0 { (secs / gone).clamp(0.05, 600.0) } else { rate };
                    *base = Some((v, Instant::now(), rate));
                }
                None => *base = Some((v, Instant::now(), 2.0)),
                _ => {}
            }
        }
        if self.clock_checked.is_some_and(|t| t.elapsed() < Duration::from_millis(700)) {
            return;
        }
        self.clock_checked = Some(Instant::now());
        let (Some(want), Some(get_h), Some(get_m), Some(set)) = (
            server_minutes(),
            self.native(cmd_file::N_GET_CLOCK_HOURS),
            self.native(cmd_file::N_GET_CLOCK_MINUTES),
            self.native(cmd_file::N_SET_CLOCK_TIME),
        ) else {
            return;
        };
        unsafe {
            let have = cmd::invoke(get_h, &Args::new(), 1).i32() * 60 + cmd::invoke(get_m, &Args::new(), 1).i32();
            let want = want as i32;
            let off = (have - want).rem_euclid(1440);
            if off.min(1440 - off) >= 1 {
                cmd::invoke(set, Args::new().i32(want / 60).i32(want % 60).i32(0).bool(true), 0);
                CLOCK_SETS.fetch_add(1, Relaxed);
            }
        }
    }
}

fn stand_in_pistol() -> Option<u32> {
    static P: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        let items = engine::weapon_items();
        // By name: the group hashes in the layout didn't match this build's items (a70-11: 131 weapons, no group hit).
        let named: Vec<(u32, String)> = items.iter().filter_map(|e| engine::text(e.name_label).map(|n| (e.hash, n))).collect();
        let p = named.iter().find(|(_, n)| n.to_lowercase().contains("pistol")).map(|(h, _)| *h);
        let pistols: Vec<String> = named.iter().take(12).map(|(h, n)| format!("{h:08x}:{n}")).collect();
        if let Ok(mut l) = WEAPON_NOTE.lock() {
            *l = format!("weapons={} pistols=[{}] stand_in={:?}", items.len(), pistols.join(","), p.map(|h| format!("{h:08x}")));
        }
        p
    })
}

static WEAPON_NOTE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// `_HIDE_PED_WEAPONS(ped, 2, true)`: what puts a drawn weapon away. c93-86-dry: on the local player it
/// (and `SET_PED_CURRENT_WEAPON_VISIBLE(false)`) made the held item "unarmed"; `SET_CURRENT_PED_WEAPON`
/// with the unarmed hash, in 3 or 7 arguments, and equipping the unarmed item left the pistol in the hand,
/// and a body told to hold nothing kept showing it (`rec: body#1 item=362c337e meant=00000000`).
const N_HIDE_PED_WEAPONS: u64 = 0x21C3_9C13_0333_7791;
static N_HIDE_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
unsafe fn put_away(ped: usize) {
    let n = N_HIDE_AT.load(Relaxed);
    if n != 0 {
        cmd::invoke(n, Args::new().handle(Handle(engine::script_handle(ped))).i32(2).bool(true), 0);
    }
}

unsafe fn arm(actor: &mut Actor, want: u32) -> Arm {
    let want = if want == UNARMED { 0 } else { want };
    let want = if want != 0 && !engine::weapon_exists(want) { stand_in_pistol().unwrap_or(want) } else { want };
    if want == actor.weapon_shown && actor.arming.is_none() {
        return Arm::Same;
    }
    if want == 0 {
        cmd::call(
            &g::SET_CURRENT_PED_WEAPON,
            Args::new().handle(Handle(engine::script_handle(actor.ptr))).u32(UNARMED).bool(true),
            0,
        );
        put_away(actor.ptr);
        actor.weapon_shown = 0;
        actor.arming = None;
        return Arm::Drawn;
    }
    // A weapon this game doesn't define (another build, a GTA V hash from a bot): a pistol of this
    // game instead, so the gun and its shots still show.
    if !engine::weapon_exists(want) {
        actor.weapon_shown = want; // don't retry every frame
        return Arm::Unknown;
    }
    let inv = engine::inventory(actor.ptr);
    if inv == 0 {
        return Arm::Waiting;
    }
    match actor.arming {
        Some((w, since)) if w == want => {
            let item = engine::find_item(inv, want);
            if item == 0 {
                if since.elapsed() > Duration::from_secs(5) {
                    actor.arming = None;
                    actor.weapon_shown = want;
                    return Arm::Unknown;
                }
                return Arm::Waiting;
            }
            if engine::weapons_enabled(actor.ptr) == Some(false) {
                engine::enable_weapons(actor.ptr);
            }
            // Both ways of drawing: the script's current-weapon call and the equip request (c93: the local
            // player needed both).
            cmd::call(&g::SET_CURRENT_PED_WEAPON, Args::new().handle(Handle(engine::script_handle(actor.ptr))).u32(want).bool(true), 0);
            engine::draw_item(actor.ptr, item);
            actor.arming = None;
            actor.weapon_shown = want;
            Arm::Drawn
        }
        _ => {
            if engine::find_item(inv, want) == 0 {
                engine::add_weapon_item(inv, want, 120);
            }
            actor.arming = Some((want, Instant::now()));
            Arm::Waiting
        }
    }
}

// Natives by hash (ScriptHookVI SDK names, A76; argument slots per its native_caller.h: a handle and a
// Vec3 take two slots each).
const N_SET_ENTITY_ANGULAR_VELOCITY: u64 = 0x6C02_4422_F1CA_C1EA;
const N_SET_VEHICLE_ENGINE_ON: u64 = 0x3465_D187_49B3_05EB;
const N_SET_VEHICLE_HANDBRAKE: u64 = 0x3B16_68EF_6E41_AE51;
/// (Vec3 from, Vec3 to, i32 damage, bool, i32 weapon, ped owner, bool audible, f32 speed, bool invisible,
/// entity ignore1, entity ignore2), per the SDK's natives.h.
const N_SHOOT_SINGLE_BULLET_IGNORE_ENTITY: u64 = 0xF485_D074_1C58_8BD1;

/// Per-frame population natives (SDK natives.h; each takes one f32 multiplier, 0 = none this frame).
const N_SET_RANDOM_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME: u64 = 0x6F1E_15F3_E06E_2BBB;
const N_SET_SCENARIO_PED_DENSITY_MULTIPLIER_THIS_FRAME: u64 = 0x5E3F_C767_85AA_9EBC;
/// (f32) persistent, per natives.h.
const N_SET_PED_DENSITY_MULTIPLIER: u64 = 0x20E1_0293_D13A_DD21;
const N_SET_VEHICLE_DENSITY_MULTIPLIER: u64 = 0x03D8_4ECC_9F9C_8B14;

/// A80: the ambient host (player id, 0 = none) and whether it's us, set by `RealGame::ambient_host`.
static AMBIENT_HOST: AtomicU32 = AtomicU32::new(0);

/// A80: relayed ambient entities waiting for the game tick (filled by `RealGame::ambient_apply`).
static AMBIENT_IN: Mutex<Vec<revived_proto::AmbientEntity>> = Mutex::new(Vec::new());

pub fn ambient_apply(entities: &[revived_proto::AmbientEntity]) {
    if let Ok(mut q) = AMBIENT_IN.lock() {
        if q.len() < 256 {
            q.extend_from_slice(entities);
        }
    }
}

pub fn set_ambient_host(host: u8, is_me: bool) {
    AMBIENT_HOST.store(host as u32 | if is_me { 0x100 } else { 0 }, Relaxed);
    if let Some(mut w) = WORLD.get().and_then(|m| m.try_lock().ok()) {
        w.amb_outfit_sent.clear();
        w.amb_outfit_state.clear();
    }
    if let Ok(mut m) = super::AMBIENT_OUTFITS_IN.lock() {
        m.clear(); // keys are per host
    }
}

/// A80: apply the host's peds too (`REVIVED_AMBIENT_PEDS=1`; off by default until outfits are on the wire).
fn ambient_peds_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_AMBIENT_PEDS").is_ok_and(|v| v == "1"))
}

/// A80: clear our own traffic while another player hosts; `REVIVED_AMBIENT_CLEAR=0` turns it off.
fn clear_local_traffic() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_AMBIENT_CLEAR").map_or(true, |v| v != "0"))
}

fn bullet_variant() -> u32 {
    static V: OnceLock<u32> = OnceLock::new();
    *V.get_or_init(|| std::env::var("REVIVED_BULLET_VARIANT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1))
}

fn test_bullet_at_me() -> Option<i32> {
    static V: OnceLock<Option<i32>> = OnceLock::new();
    *V.get_or_init(|| std::env::var("REVIVED_TEST_BULLET_AT_ME").ok().and_then(|v| v.trim().parse().ok()))
}

/// A78: remote shots also fire a real (zero-damage) bullet; `REVIVED_SHOT_BULLET=0` turns it off.
fn bullet_shots() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("REVIVED_SHOT_BULLET").map_or(true, |v| v != "0"))
}
