//! Game-thread bridge between `dedicated::World` and the sandboxed client Luau plugin host (Phase 2).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use super::*;
use crate::game::{
    menu::Action as MenuAction, CLIENT_ACTIONS_IN, LOCAL_ID, PLUGIN_RPCS_IN, PLUGIN_RPCS_OUT, RESOURCE_MANIFEST_IN,
    SERVER_IP, STATE_BAGS_IN, UI_BUNDLE_IN, UI_COMMANDS_OUT, UI_MESSAGES_IN,
};
use crate::plugins::natives::{NativeArg, SafeNativeCall};
use crate::plugins::sync::ResourceSyncClient;
use crate::plugins::{
    parse_client_action, ClientEffect, ClientPeerSnap, ClientPluginHost, ClientWorldSnap, ParsedClientAction, PluginBlip,
};
use revived_script::VmConfig;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(key: i32) -> i16;
}

const N_FREEZE_ENTITY_POSITION: u64 = 0x294E_68AB_8261_0485;
const N_GET_PED_ARMOUR: u64 = 0x6FC6_758E_4241_EB7C;
const N_GET_PED_ARMOUR_IN_SLOT: u64 = 0x8A0D_0444_46E8_FB87;
const N_GET_PED_MAX_ARMOUR_IN_SLOT: u64 = 0x9B2B_5774_6024_69A3;
const N_SET_PED_ARMOUR_IN_SLOT: u64 = 0xC335_7AF4_A6E5_DEC9;

pub(super) struct PluginRuntime {
    pub host: ClientPluginHost,
    pub sync: ResourceSyncClient,
    pub blips: BTreeMap<u32, PluginBlip>,
    pressed: BTreeMap<u16, bool>,
    started: Instant,
    last_tick: Option<Instant>,
}

impl Default for PluginRuntime {
    fn default() -> Self {
        Self {
            host: ClientPluginHost::new(),
            sync: ResourceSyncClient::new(ResourceSyncClient::default_cache_dir()),
            blips: BTreeMap::new(),
            pressed: BTreeMap::new(),
            started: Instant::now(),
            last_tick: None,
        }
    }
}

fn game_foreground() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        pid == GetCurrentProcessId()
    }
}

fn joaat(s: &str) -> u32 {
    let mut h: u32 = 0;
    for b in s.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h = h.wrapping_add(h << 15);
    h
}

fn parse_model_hash(s: &str) -> u64 {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        if let Ok(v) = u64::from_str_radix(hex, 16) {
            return v;
        }
    }
    if let Ok(v) = t.parse::<u64>() {
        return v;
    }
    u64::from(joaat(t))
}

impl World {
    pub(super) fn plugin_tick(&mut self, local: usize, local_ok: bool, peers: &[Peer]) {
        let local_id = LOCAL_ID.load(Relaxed);
        if local_id == 0 {
            if !self.plugin_rt.host.loaded_plugins.is_empty() || self.plugin_rt.host.bundle_hash.is_some() {
                self.plugin_rt.host.unload_all();
                self.plugin_rt.sync.reset();
                self.plugin_rt.blips.clear();
                self.plugin_rt.pressed.clear();
                self.apply_plugin_effects(local, local_ok);
            }
            return;
        }

        // 1. Kick off background HTTP resource sync whenever a new manifest arrives.
        if let Some((http_port, token, hash)) = RESOURCE_MANIFEST_IN.lock().ok().and_then(|mut m| m.take()) {
            if let Some(ip) = SERVER_IP.lock().ok().and_then(|i| *i) {
                self.plugin_rt.sync.request_sync(ip, http_port, token, hash);
            }
        }
        if let Some(res) = self.plugin_rt.sync.take_ready() {
            match res {
                Ok(bundle) => {
                    if let Ok(mut slot) = UI_BUNDLE_IN.lock() {
                        *slot = Some(bundle.clone());
                    }
                    self.plugin_rt.host.load_bundle(&bundle, VmConfig::client());
                }
                Err(e) => {
                    self.plugin_rt.host.logs.push(format!("resource sync failed: {e}"));
                }
            }
        }

        // 2. Execute built-in server-to-client actions (`Event::ClientAction`).
        let actions: Vec<(u8, Vec<u8>)> = CLIENT_ACTIONS_IN
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for (act, payload) in actions {
            if let Some(parsed) = parse_client_action(act, &payload) {
                self.run_client_action(local, local_ok, parsed);
            }
        }

        // 3. Sync world snapshot, StateBags, incoming RPCs and UI messages into the Luau host.
        let now = Instant::now();
        let now_us = self.plugin_rt.started.elapsed().as_micros() as u64;
        let dt = self.plugin_rt.last_tick.map_or(0.016, |t| now.duration_since(t).as_secs_f32().min(0.25));
        self.plugin_rt.last_tick = Some(now);

        let local_pos = if local_ok {
            let p = unsafe { engine::position(local) };
            Some([f64::from(p.x), f64::from(p.y), f64::from(p.z)])
        } else {
            None
        };
        let peer_snaps = peers
            .iter()
            .map(|p| ClientPeerSnap {
                id: p.id,
                name: p.name.clone(),
                pos: [f64::from(p.at.x), f64::from(p.at.y), f64::from(p.at.z)],
            })
            .collect();
        self.plugin_rt.host.sync_world(ClientWorldSnap {
            now_us,
            local_id,
            local_pos,
            peers: peer_snaps,
        });

        let bags: Vec<(u8, u16, String, Vec<u8>)> = STATE_BAGS_IN
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for (scope, target, key, val) in bags {
            self.plugin_rt.host.apply_state_bag(scope, target, key, val);
        }

        let rpcs: Vec<(String, String, Vec<u8>)> = PLUGIN_RPCS_IN
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for (plugin, channel, payload) in rpcs {
            self.plugin_rt.host.on_server_rpc(&plugin, &channel, &payload);
        }

        let ui_msgs: Vec<(String, String, Vec<u8>)> = UI_MESSAGES_IN
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for (plugin, channel, payload) in ui_msgs {
            self.plugin_rt.host.on_ui_message(&plugin, &channel, &payload);
        }

        // 4. Poll plugin keybinds on press edges while the game window is focused, F8 menu is closed,
        //    and no plugin UI currently holds keyboard capture.
        if INTERACTIVE.load(Relaxed) && !self.menu.open && !crate::ui::input::has_keyboard_focus() && game_foreground() {
            let vks = self.plugin_rt.host.bound_vks();
            for vk in vks {
                let down = unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
                let prev = self.plugin_rt.pressed.insert(vk, down).unwrap_or(false);
                if down && !prev {
                    self.plugin_rt.host.dispatch_key_press(vk);
                }
            }
        }

        // 5. Step timers and per-frame callbacks within budget, then apply outbound effects.
        self.plugin_rt.host.tick(now_us, dt);
        self.apply_plugin_effects(local, local_ok);
    }

    fn run_client_action(&mut self, local: usize, local_ok: bool, action: ParsedClientAction) {
        if !local_ok {
            return;
        }
        match action {
            ParsedClientAction::Notify(_) => {} // handled into `join_alerts` in `core::session`
            ParsedClientAction::Teleport([x, y, z]) => {
                let to = Vec3::new(x as f32, y as f32, z as f32);
                unsafe {
                    if let Some(car) = engine::ped_vehicle(local) {
                        engine::set_entity_position(car, Vec3::new(to.x, to.y, to.z + 0.5), true);
                    } else {
                        engine::set_ped_position(local, to, true);
                    }
                }
            }
            ParsedClientAction::Heal => {
                self.menu.actions.push(MenuAction::Heal);
                self.trainer.log.push("plugin action: heal".into());
            }
            ParsedClientAction::GiveArmor(amount) => {
                let n_set = self.native(N_SET_PED_ARMOUR_IN_SLOT);
                let n_get = self.native(N_GET_PED_ARMOUR);
                let n_max = self.native(N_GET_PED_MAX_ARMOUR_IN_SLOT);
                let n_get_slot = self.native(N_GET_PED_ARMOUR_IN_SLOT);
                if let Some(f) = n_set {
                    unsafe {
                        let me = Handle(engine::script_handle(local));
                        let amt_f = f32::from(amount);
                        let before_raw = n_get.map(|g| cmd::invoke(g, Args::new().handle(me), 1).i32()).unwrap_or(0);
                        let before_f = f32::from_bits(before_raw as u32);
                        let mut maxes = [0.0f32; 4];
                        let mut before_slots = [0.0f32; 4];
                        for s in 0..4i32 {
                            if let Some(m) = n_max {
                                maxes[s as usize] = f32::from_bits(cmd::invoke(m, Args::new().handle(me).i32(s), 1).i32() as u32);
                            }
                            if let Some(gs) = n_get_slot {
                                before_slots[s as usize] = f32::from_bits(cmd::invoke(gs, Args::new().handle(me).i32(s), 1).i32() as u32);
                            }
                        }
                        // GTA VI's *_ARMOUR_IN_SLOT natives use float values; try slot 0 with f32 first,
                        // then fall back to any other slot with max > 0 (or slot 1) if total armor didn't rise.
                        cmd::invoke(f, Args::new().handle(me).i32(0).f32(amt_f), 0);
                        let mut after_raw = n_get.map(|g| cmd::invoke(g, Args::new().handle(me), 1).i32()).unwrap_or(0);
                        if after_raw == before_raw {
                            for s in 1..4i32 {
                                if maxes[s as usize] > 0.0 || s == 1 {
                                    cmd::invoke(f, Args::new().handle(me).i32(s).f32(amt_f), 0);
                                }
                            }
                            after_raw = n_get.map(|g| cmd::invoke(g, Args::new().handle(me), 1).i32()).unwrap_or(0);
                        }
                        let after_f = f32::from_bits(after_raw as u32);
                        self.trainer.log.push(format!(
                            "plugin action: giveArmor({amount}) before=({before_raw}/{before_f:.1}) after=({after_raw}/{after_f:.1}) max_slots={maxes:?} before_slots={before_slots:?}"
                        ));
                    }
                } else {
                    self.menu.actions.push(MenuAction::Armor);
                    self.trainer.log.push(format!("plugin action: giveArmor({amount}) fallback->MenuAction::Armor"));
                }
            }
            ParsedClientAction::SpawnVehicle(model) => {
                let h = parse_model_hash(&model);
                if h != 0 {
                    self.menu.actions.push(MenuAction::Spawn(h));
                    self.trainer.log.push(format!("plugin action: spawnVehicle({model} -> 0x{h:08x})"));
                }
            }
            ParsedClientAction::SetWanted(0) => {
                self.menu.actions.push(MenuAction::NeverWanted(true));
                self.menu.actions.push(MenuAction::NeverWanted(false));
                self.trainer.log.push("plugin action: setWanted(0)".into());
            }
            ParsedClientAction::SetWanted(_) => {}
            ParsedClientAction::Freeze(on) => {
                if let Some(f) = self.native(N_FREEZE_ENTITY_POSITION) {
                    unsafe {
                        let me = Handle(engine::script_handle(local));
                        cmd::invoke(f, Args::new().handle(me).bool(on), 0);
                    }
                }
            }
            ParsedClientAction::SetWaypoint(x, y) => {
                self.menu.actions.push(MenuAction::WaypointAt(x, y));
            }
            ParsedClientAction::SetModel(model) => {
                let target = if model.is_empty() || model.eq_ignore_ascii_case("default") {
                    None
                } else {
                    Some(parse_model_hash(&model))
                };
                self.menu.actions.push(MenuAction::Model(target));
            }
        }
    }

    fn apply_plugin_effects(&mut self, local: usize, local_ok: bool) {
        let effects = self.plugin_rt.host.drain_effects();
        for eff in effects {
            match eff {
                ClientEffect::EmitRpc { plugin, channel, payload } => {
                    if let Ok(mut q) = PLUGIN_RPCS_OUT.lock() {
                        if q.len() < 64 {
                            q.push((plugin, channel, payload));
                        }
                    }
                }
                ClientEffect::AddBlip(blip) => {
                    self.plugin_rt.blips.insert(blip.handle, blip);
                }
                ClientEffect::RemoveBlip(handle) => {
                    self.plugin_rt.blips.remove(&handle);
                }
                ClientEffect::NativeCall(call) => {
                    if local_ok {
                        self.exec_safe_native(local, &call);
                    }
                }
                ClientEffect::Ui(cmd) => {
                    if let Ok(mut q) = UI_COMMANDS_OUT.lock() {
                        if q.len() < 128 {
                            q.push(cmd);
                        }
                    }
                }
            }
        }
        // Forward client plugin logs into the trainer/menu log ring (capped per tick).
        for line in self.plugin_rt.host.drain_logs().into_iter().take(8) {
            if self.trainer.log.len() < 32 {
                self.trainer.log.push(format!("plugin: {line}"));
            }
        }
    }

    fn exec_safe_native(&mut self, local: usize, call: &SafeNativeCall) {
        let Some(handler) = self.native(call.hash) else { return };
        let mut args = Args::new();
        for arg in &call.args {
            match *arg {
                NativeArg::LocalPed => {
                    args.handle(Handle(unsafe { engine::script_handle(local) }));
                }
                NativeArg::LocalVeh => {
                    let Some(car) = (unsafe { engine::ped_vehicle(local) }) else { return };
                    args.handle(Handle(unsafe { engine::script_handle(car) }));
                }
                NativeArg::Vec3([x, y, z]) => {
                    args.vec3(Vec3::new(x, y, z));
                }
                NativeArg::F32(v) => {
                    args.f32(v);
                }
                NativeArg::I32(v) => {
                    args.i32(v);
                }
                NativeArg::U32(v) => {
                    args.u32(v);
                }
                NativeArg::Bool(v) => {
                    args.bool(v);
                }
            }
        }
        unsafe {
            cmd::invoke(handler, &args, 0);
        }
    }
}
