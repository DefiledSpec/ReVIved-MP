//! Sandboxed client-side Luau runtime, safe Game/Native bridge, resource teardown tracker,
//! and built-in `Event::ClientAction` parser (MyVived Phase 2).

pub mod natives;
pub mod sync;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use revived_proto::{client_action, state_scope, MAX_CHANNEL_NAME, MAX_PLUGIN_NAME, MAX_PLUGIN_PAYLOAD};
use revived_resources::http::SyncedBundle;
use revived_resources::Capabilities;
use revived_script::mlua::{self, Function, LuaSerdeExt, RegistryKey, Table, Value};
use revived_script::{ScriptVm, TimerQueue, VmConfig};

use self::natives::SafeNativeCall;

/// Maximum consecutive tick budget overruns before a plugin's `onTick` handler is suspended.
pub const MAX_TICK_OVERRUNS: u32 = 3;

/// Peer snapshot visible to client Luau scripts (`world.players()`).
#[derive(Clone, Debug)]
pub struct ClientPeerSnap {
    pub id: u8,
    pub name: String,
    pub pos: [f64; 3],
}

/// World snapshot published by the game thread before ticking client scripts.
#[derive(Clone, Debug, Default)]
pub struct ClientWorldSnap {
    pub now_us: u64,
    pub local_id: u8,
    pub local_pos: Option<[f64; 3]>,
    pub peers: Vec<ClientPeerSnap>,
}

/// A blip created by a client plugin, automatically removed on disconnect/unload.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginBlip {
    pub handle: u32,
    pub plugin: String,
    pub pos: [f64; 3],
    pub label: String,
    pub color: u32,
}

/// Outbound UI commands queued by client Luau scripts for Phase 3's WebView2 NUI layer.
#[derive(Clone, Debug, PartialEq)]
pub enum UiCommand {
    LoadPage { plugin: String, entry_path: String },
    Show { plugin: String, visible: bool },
    SetFocus { plugin: String, keyboard: bool, cursor: bool },
    Send { plugin: String, json: Vec<u8> },
    ClearAll,
}

/// Outbound effects queued by client Luau scripts and applied by the game thread.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientEffect {
    EmitRpc { plugin: String, channel: String, payload: Vec<u8> },
    AddBlip(PluginBlip),
    RemoveBlip(u32),
    NativeCall(SafeNativeCall),
    Ui(UiCommand),
}

struct TickEntry {
    plugin: String,
    callback: RegistryKey,
    overruns: u32,
    disabled: bool,
}

struct KeybindEntry {
    plugin: String,
    vk: u16,
    callback: RegistryKey,
}

struct StateListener {
    callback: RegistryKey,
}

struct ClientShared {
    world: ClientWorldSnap,
    state_bags: BTreeMap<(u8, u16, String), Vec<u8>>,
    outbox: Vec<ClientEffect>,
    timers: TimerQueue,
    next_blip: u32,
    active_blips: BTreeMap<u32, String>,
    server_rpcs: BTreeMap<(String, String), Vec<RegistryKey>>,
    ui_handlers: BTreeMap<(String, String), Vec<RegistryKey>>,
    ticks: Vec<TickEntry>,
    keybinds: Vec<KeybindEntry>,
    state_listeners: Vec<StateListener>,
}

impl Default for ClientShared {
    fn default() -> Self {
        Self {
            world: ClientWorldSnap::default(),
            state_bags: BTreeMap::new(),
            outbox: Vec::new(),
            timers: TimerQueue::default(),
            next_blip: 1,
            active_blips: BTreeMap::new(),
            server_rpcs: BTreeMap::new(),
            ui_handlers: BTreeMap::new(),
            ticks: Vec::new(),
            keybinds: Vec::new(),
            state_listeners: Vec::new(),
        }
    }
}

/// Hosts all downloaded client Luau scripts for the active server session.
pub struct ClientPluginHost {
    vm: Option<ScriptVm>,
    shared: Arc<Mutex<ClientShared>>,
    pub loaded_plugins: Vec<String>,
    pub bundle_hash: Option<[u8; 32]>,
    pub logs: Vec<String>,
}

impl Default for ClientPluginHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientPluginHost {
    pub fn new() -> Self {
        Self {
            vm: None,
            shared: Arc::new(Mutex::new(ClientShared::default())),
            loaded_plugins: Vec::new(),
            bundle_hash: None,
            logs: Vec::new(),
        }
    }

    /// Loads a verified [`SyncedBundle`], unloading any previous session's plugins first.
    pub fn load_bundle(&mut self, bundle: &SyncedBundle, vm_cfg: VmConfig) {
        self.unload_all();
        let vm = match ScriptVm::new(vm_cfg) {
            Ok(vm) => vm,
            Err(e) => {
                self.logs.push(format!("client luau vm init failed: {e}"));
                return;
            }
        };

        for plugin in &bundle.manifest.plugins {
            let name = plugin.name.clone();
            let caps = plugin.capabilities.clone();
            let res = vm.run_guarded(|lua| {
                let empty_cfg = serde_json::json!({});
                let env = vm.make_plugin_env(&name, &empty_cfg)?;
                build_client_globals(lua, &env, &name, &caps, Arc::clone(&self.shared))?;
                for rel in &plugin.client_scripts {
                    let Some(src) = bundle.script_source(&name, rel) else {
                        return Err(mlua::Error::RuntimeError(format!("missing client script {rel:?}")));
                    };
                    lua.load(src)
                        .set_name(format!("@{name}/{rel}"))
                        .set_environment(env.clone())
                        .exec()?;
                }
                Ok(())
            });
            match res {
                Ok(()) => {
                    self.loaded_plugins.push(name.clone());
                    if caps.ui {
                        if let Some(page) = &plugin.ui_page {
                            if let Ok(mut st) = self.shared.lock() {
                                st.outbox.push(ClientEffect::Ui(UiCommand::LoadPage {
                                    plugin: name.clone(),
                                    entry_path: page.clone(),
                                }));
                            }
                        }
                    }
                    self.logs.push(format!("client plugin loaded: {name} v{}", plugin.version));
                }
                Err(e) => {
                    self.logs.push(format!("client plugin {name:?} failed: {e}"));
                }
            }
        }

        self.logs.extend(vm.drain_logs());
        self.bundle_hash = Some(bundle.manifest_hash);
        self.vm = Some(vm);
    }

    /// Tears down every loaded client script and emits cleanup effects for all tracked blips & UIs.
    pub fn unload_all(&mut self) {
        let mut cleanup = Vec::new();
        if let Ok(mut st) = self.shared.lock() {
            for handle in st.active_blips.keys().copied().collect::<Vec<_>>() {
                cleanup.push(ClientEffect::RemoveBlip(handle));
            }
            if !self.loaded_plugins.is_empty() || self.vm.is_some() {
                cleanup.push(ClientEffect::Ui(UiCommand::ClearAll));
            }
            st.active_blips.clear();
            st.server_rpcs.clear();
            st.ui_handlers.clear();
            st.ticks.clear();
            st.keybinds.clear();
            st.state_listeners.clear();
            st.timers = TimerQueue::default();
            st.state_bags.clear();
            st.outbox.extend(cleanup);
        }
        if let Some(vm) = self.vm.take() {
            self.logs.extend(vm.drain_logs());
        }
        self.loaded_plugins.clear();
        self.bundle_hash = None;
    }

    /// Updates live local/peer state before running ticks or event callbacks.
    pub fn sync_world(&self, snap: ClientWorldSnap) {
        if let Ok(mut st) = self.shared.lock() {
            st.world = snap;
        }
    }

    /// Applies an incoming replicated `Event::StateBag` and fires `onStateChange` listeners.
    pub fn apply_state_bag(&mut self, scope: u8, target: u16, key: String, value: Vec<u8>) {
        if let Ok(mut st) = self.shared.lock() {
            if value.is_empty() {
                st.state_bags.remove(&(scope, target, key.clone()));
            } else {
                st.state_bags.insert((scope, target, key.clone()), value.clone());
            }
        }
        let Some(vm) = &self.vm else { return };
        let count = self.shared.lock().map(|st| st.state_listeners.len()).unwrap_or(0);
        for idx in 0..count {
            let res = vm.run_guarded(|lua| {
                let func = {
                    let st = self.shared.lock().unwrap();
                    let Some(l) = st.state_listeners.get(idx) else { return Ok(()) };
                    lua.registry_value::<Function>(&l.callback)?
                };
                let val = vm.json_bytes_to_value(&value)?;
                func.call::<()>((scope, target, key.as_str(), val))
            });
            if let Err(e) = res {
                self.logs.push(format!("client plugin onStateChange error: {e}"));
            }
        }
        self.logs.extend(vm.drain_logs());
    }

    /// Delivers an incoming `Event::PluginRpc` from the server to the matching plugin's `onServer` handlers.
    pub fn on_server_rpc(&mut self, plugin: &str, channel: &str, payload: &[u8]) {
        let Some(vm) = &self.vm else { return };
        let count = self
            .shared
            .lock()
            .ok()
            .and_then(|st| st.server_rpcs.get(&(plugin.to_string(), channel.to_string())).map(Vec::len))
            .unwrap_or(0);
        for idx in 0..count {
            let res = vm.run_guarded(|lua| {
                let func = {
                    let st = self.shared.lock().unwrap();
                    let Some(list) = st.server_rpcs.get(&(plugin.to_string(), channel.to_string())) else {
                        return Ok(());
                    };
                    let Some(k) = list.get(idx) else { return Ok(()) };
                    lua.registry_value::<Function>(k)?
                };
                let val = vm.json_bytes_to_value(payload)?;
                func.call::<()>(val)
            });
            if let Err(e) = res {
                self.logs.push(format!("client plugin {plugin}:{channel} rpc error: {e}"));
            }
        }
        self.logs.extend(vm.drain_logs());
    }

    /// Delivers a UI -> client script message (used by Phase 3 WebView2 NUI bridge).
    pub fn on_ui_message(&mut self, plugin: &str, channel: &str, json_payload: &[u8]) {
        let Some(vm) = &self.vm else { return };
        let count = self
            .shared
            .lock()
            .ok()
            .and_then(|st| st.ui_handlers.get(&(plugin.to_string(), channel.to_string())).map(Vec::len))
            .unwrap_or(0);
        for idx in 0..count {
            let res = vm.run_guarded(|lua| {
                let func = {
                    let st = self.shared.lock().unwrap();
                    let Some(list) = st.ui_handlers.get(&(plugin.to_string(), channel.to_string())) else {
                        return Ok(());
                    };
                    let Some(k) = list.get(idx) else { return Ok(()) };
                    lua.registry_value::<Function>(k)?
                };
                let val = vm.json_bytes_to_value(json_payload)?;
                func.call::<()>(val)
            });
            if let Err(e) = res {
                self.logs.push(format!("client plugin {plugin} ui:{channel} error: {e}"));
            }
        }
        self.logs.extend(vm.drain_logs());
    }

    /// Returns the distinct Win32 virtual key codes currently bound by plugins.
    pub fn bound_vks(&self) -> Vec<u16> {
        self.shared
            .lock()
            .map(|st| st.keybinds.iter().map(|k| k.vk).collect::<BTreeSet<_>>().into_iter().collect())
            .unwrap_or_default()
    }

    /// Fires all keybind callbacks registered for virtual key `vk` on a press edge.
    pub fn dispatch_key_press(&mut self, vk: u16) {
        let Some(vm) = &self.vm else { return };
        let count = self.shared.lock().map(|st| st.keybinds.len()).unwrap_or(0);
        for idx in 0..count {
            let res = vm.run_guarded(|lua| {
                let (plugin, func) = {
                    let st = self.shared.lock().unwrap();
                    let Some(entry) = st.keybinds.get(idx) else { return Ok(()) };
                    if entry.vk != vk {
                        return Ok(());
                    }
                    (entry.plugin.clone(), lua.registry_value::<Function>(&entry.callback)?)
                };
                func.call::<()>(()).map_err(|e| mlua::Error::RuntimeError(format!("[{plugin}] {e}")))
            });
            if let Err(e) = res {
                self.logs.push(format!("client plugin keybind error: {e}"));
            }
        }
        self.logs.extend(vm.drain_logs());
    }

    /// Steps due timers and `onTick(dt)` callbacks within the client budget guard.
    pub fn tick(&mut self, now_us: u64, dt_secs: f32) {
        let Some(vm) = &self.vm else { return };
        // 1. Timers
        let due = match self.shared.lock() {
            Ok(mut st) => {
                st.world.now_us = now_us;
                st.timers.take_due(now_us)
            }
            Err(_) => return,
        };
        for timer in due {
            let res = vm.run_guarded(|lua| {
                let func = lua.registry_value::<Function>(&timer.callback)?;
                func.call::<()>(())
            });
            if let Err(e) = res {
                self.logs.push(format!("client plugin {} timer #{} error: {e}", timer.plugin, timer.id));
            }
            if let Some(interval_us) = timer.repeat_interval_us {
                if let Ok(mut st) = self.shared.lock() {
                    st.timers.reschedule(timer.id, timer.plugin, now_us, interval_us, timer.callback);
                }
            } else {
                let _ = vm.lua().remove_registry_value(timer.callback);
            }
        }

        // 2. Per-frame `onTick(dt)` handlers with overrun circuit-breaker
        let tick_count = self.shared.lock().map(|st| st.ticks.len()).unwrap_or(0);
        for idx in 0..tick_count {
            let entry_info = {
                let Ok(st) = self.shared.lock() else { break };
                let Some(t) = st.ticks.get(idx) else { continue };
                if t.disabled {
                    continue;
                }
                t.plugin.clone()
            };
            let res = vm.run_guarded(|lua| {
                let func = {
                    let st = self.shared.lock().unwrap();
                    lua.registry_value::<Function>(&st.ticks[idx].callback)?
                };
                func.call::<()>(dt_secs)
            });
            match res {
                Ok(()) => {
                    if let Ok(mut st) = self.shared.lock() {
                        if let Some(t) = st.ticks.get_mut(idx) {
                            t.overruns = 0;
                        }
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let is_budget = msg.contains("budget");
                    self.logs.push(format!("client plugin {entry_info:?} onTick error: {msg}"));
                    if is_budget {
                        if let Ok(mut st) = self.shared.lock() {
                            if let Some(t) = st.ticks.get_mut(idx) {
                                t.overruns += 1;
                                if t.overruns >= MAX_TICK_OVERRUNS {
                                    t.disabled = true;
                                    self.logs.push(format!(
                                        "client plugin {entry_info:?} onTick disabled after {} consecutive budget overruns",
                                        t.overruns
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        self.logs.extend(vm.drain_logs());
    }

    pub fn drain_effects(&self) -> Vec<ClientEffect> {
        self.shared
            .lock()
            .map(|mut st| std::mem::take(&mut st.outbox))
            .unwrap_or_default()
    }

    pub fn drain_logs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.logs)
    }

    /// Reads a replicated StateBag value as raw UTF-8 JSON bytes (useful for diagnostics & tests).
    pub fn state_raw(&self, scope: u8, target: u16, key: &str) -> Option<Vec<u8>> {
        self.shared
            .lock()
            .ok()?
            .state_bags
            .get(&(scope, target, key.to_string()))
            .cloned()
    }
}

fn build_client_globals(
    lua: &mlua::Lua,
    env: &Table,
    plugin: &str,
    caps: &Capabilities,
    shared: Arc<Mutex<ClientShared>>,
) -> mlua::Result<()> {
    // 1. `revived` table
    let revived = lua.create_table()?;
    revived.set("plugin", plugin)?;

    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        revived.set(
            "onServer",
            lua.create_function(move |lua, (channel, func): (String, Function)| {
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().server_rpcs.entry((pname.clone(), channel)).or_default().push(key);
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        revived.set(
            "emitServer",
            lua.create_function(move |lua, (channel, payload): (String, Value)| {
                let json: serde_json::Value = lua.from_value(payload)?;
                let bytes = serde_json::to_vec(&json).map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                if bytes.len() > MAX_PLUGIN_PAYLOAD {
                    return Err(mlua::Error::RuntimeError(format!(
                        "payload {} bytes exceeds {MAX_PLUGIN_PAYLOAD} byte limit",
                        bytes.len()
                    )));
                }
                sh.lock().unwrap().outbox.push(ClientEffect::EmitRpc {
                    plugin: truncate_str(&pname, MAX_PLUGIN_NAME),
                    channel: truncate_str(&channel, MAX_CHANNEL_NAME),
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        revived.set(
            "onTick",
            lua.create_function(move |lua, func: Function| {
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().ticks.push(TickEntry {
                    plugin: pname.clone(),
                    callback: key,
                    overruns: 0,
                    disabled: false,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        revived.set(
            "setTimeout",
            lua.create_function(move |lua, (delay_ms, func): (u64, Function)| {
                let key = lua.create_registry_value(func)?;
                let mut st = sh.lock().unwrap();
                let now = st.world.now_us;
                Ok(st.timers.set_timeout(pname.clone(), now, delay_ms, key))
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        revived.set(
            "setInterval",
            lua.create_function(move |lua, (interval_ms, func): (u64, Function)| {
                let key = lua.create_registry_value(func)?;
                let mut st = sh.lock().unwrap();
                let now = st.world.now_us;
                Ok(st.timers.set_interval(pname.clone(), now, interval_ms, key))
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        revived.set(
            "clearTimer",
            lua.create_function(move |lua, id: u64| {
                if let Some(key) = sh.lock().unwrap().timers.cancel(id) {
                    let _ = lua.remove_registry_value(key);
                }
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        revived.set(
            "onStateChange",
            lua.create_function(move |lua, func: Function| {
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().state_listeners.push(StateListener { callback: key });
                Ok(())
            })?,
        )?;
    }
    revived.set("state", build_readonly_state(lua, state_scope::GLOBAL, None, Arc::clone(&shared))?)?;
    env.set("revived", revived)?;

    // 2. `player` table
    let player = lua.create_table()?;
    {
        let sh = Arc::clone(&shared);
        player.set("id", lua.create_function(move |_, ()| Ok(sh.lock().unwrap().world.local_id))?)?;
    }
    {
        let sh = Arc::clone(&shared);
        player.set(
            "pos",
            lua.create_function(move |lua, ()| {
                match sh.lock().unwrap().world.local_pos {
                    Some([x, y, z]) => {
                        let t = lua.create_table()?;
                        t.set("x", x)?;
                        t.set("y", y)?;
                        t.set("z", z)?;
                        Ok(Value::Table(t))
                    }
                    None => Ok(Value::Nil),
                }
            })?,
        )?;
    }
    player.set("state", build_readonly_state(lua, state_scope::PLAYER, Some(true), Arc::clone(&shared))?)?;
    env.set("player", player)?;

    // 3. `world` table
    let world = lua.create_table()?;
    {
        let sh = Arc::clone(&shared);
        world.set(
            "players",
            lua.create_function(move |lua, ()| {
                let peers = sh.lock().unwrap().world.peers.clone();
                let list = lua.create_table()?;
                for (i, p) in peers.into_iter().enumerate() {
                    let t = lua.create_table()?;
                    t.set("id", p.id)?;
                    t.set("name", p.name)?;
                    let pos = lua.create_table()?;
                    pos.set("x", p.pos[0])?;
                    pos.set("y", p.pos[1])?;
                    pos.set("z", p.pos[2])?;
                    t.set("pos", pos)?;
                    list.set(i + 1, t)?;
                }
                Ok(list)
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        world.set(
            "addBlip",
            lua.create_function(move |_, (x, y, z, label, color): (f64, f64, f64, Option<String>, Option<u32>)| {
                if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                    return Err(mlua::Error::RuntimeError("addBlip: non-finite coordinates".into()));
                }
                let mut st = sh.lock().unwrap();
                if st.active_blips.len() >= 128 {
                    return Err(mlua::Error::RuntimeError("too many plugin blips (max 128)".into()));
                }
                let handle = st.next_blip;
                st.next_blip += 1;
                st.active_blips.insert(handle, pname.clone());
                st.outbox.push(ClientEffect::AddBlip(PluginBlip {
                    handle,
                    plugin: pname.clone(),
                    pos: [x, y, z],
                    label: label.unwrap_or_default(),
                    color: color.unwrap_or(0x74EDCC),
                }));
                Ok(handle)
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        world.set(
            "removeBlip",
            lua.create_function(move |_, handle: u32| {
                let mut st = sh.lock().unwrap();
                if st.active_blips.get(&handle).is_some_and(|owner| owner == &pname) {
                    st.active_blips.remove(&handle);
                    st.outbox.push(ClientEffect::RemoveBlip(handle));
                }
                Ok(())
            })?,
        )?;
    }
    env.set("world", world)?;

    // 4. `input` table (capability-gated)
    let input = lua.create_table()?;
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        let allow_keys = caps.keybinds;
        input.set(
            "bindKey",
            lua.create_function(move |lua, (key_name, func): (String, Function)| {
                if !allow_keys {
                    return Err(mlua::Error::RuntimeError("plugin lacks 'keybinds' capability".into()));
                }
                let Some(vk) = parse_key_name(&key_name) else {
                    return Err(mlua::Error::RuntimeError(format!("unknown key name {key_name:?}")));
                };
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().keybinds.push(KeybindEntry { plugin: pname.clone(), vk, callback: key });
                Ok(())
            })?,
        )?;
    }
    env.set("input", input)?;

    // 5. `native` table (capability-gated + typed allowlist)
    let native = lua.create_table()?;
    {
        let sh = Arc::clone(&shared);
        let caps_clone = caps.clone();
        native.set(
            "call",
            lua.create_function(move |_, (name, args): (String, mlua::Variadic<Value>)| {
                let call = natives::build_call(&caps_clone, &name, &args)?;
                sh.lock().unwrap().outbox.push(ClientEffect::NativeCall(call));
                Ok(())
            })?,
        )?;
    }
    env.set("native", native)?;

    // 6. `ui` table (capability-gated, Phase 3 NUI bridge)
    let ui = lua.create_table()?;
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        let allow_ui = caps.ui;
        ui.set(
            "show",
            lua.create_function(move |_, visible: bool| {
                if !allow_ui {
                    return Err(mlua::Error::RuntimeError("plugin lacks 'ui' capability".into()));
                }
                sh.lock().unwrap().outbox.push(ClientEffect::Ui(UiCommand::Show { plugin: pname.clone(), visible }));
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        let allow_ui = caps.ui;
        ui.set(
            "setFocus",
            lua.create_function(move |_, (keyboard, cursor): (bool, Option<bool>)| {
                if !allow_ui {
                    return Err(mlua::Error::RuntimeError("plugin lacks 'ui' capability".into()));
                }
                sh.lock().unwrap().outbox.push(ClientEffect::Ui(UiCommand::SetFocus {
                    plugin: pname.clone(),
                    keyboard,
                    cursor: cursor.unwrap_or(keyboard),
                }));
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        let allow_ui = caps.ui;
        ui.set(
            "send",
            lua.create_function(move |lua, payload: Value| {
                if !allow_ui {
                    return Err(mlua::Error::RuntimeError("plugin lacks 'ui' capability".into()));
                }
                let json: serde_json::Value = lua.from_value(payload)?;
                let bytes = serde_json::to_vec(&json).map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                sh.lock().unwrap().outbox.push(ClientEffect::Ui(UiCommand::Send { plugin: pname.clone(), json: bytes }));
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin.to_string();
        let allow_ui = caps.ui;
        ui.set(
            "onMessage",
            lua.create_function(move |lua, (channel, func): (String, Function)| {
                if !allow_ui {
                    return Err(mlua::Error::RuntimeError("plugin lacks 'ui' capability".into()));
                }
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().ui_handlers.entry((pname.clone(), channel)).or_default().push(key);
                Ok(())
            })?,
        )?;
    }
    env.set("ui", ui)?;

    Ok(())
}

fn build_readonly_state(
    lua: &mlua::Lua,
    scope: u8,
    use_local_id: Option<bool>,
    shared: Arc<Mutex<ClientShared>>,
) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set(
        "get",
        lua.create_function(move |lua, (_self, key): (Value, String)| {
            let st = shared.lock().unwrap();
            let target = if use_local_id == Some(true) { u16::from(st.world.local_id) } else { 0 };
            let bytes = st.state_bags.get(&(scope, target, key)).cloned();
            drop(st);
            match bytes {
                Some(b) if !b.is_empty() => {
                    let json: serde_json::Value =
                        serde_json::from_slice(&b).map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    lua.to_value(&json)
                }
                _ => Ok(Value::Nil),
            }
        })?,
    )?;
    Ok(tbl)
}

/// Maps human-friendly key names (e.g. `"E"`, `"F5"`, `"G"`, `"TAB"`) to Win32 virtual key codes.
pub fn parse_key_name(name: &str) -> Option<u16> {
    let up = name.trim().to_ascii_uppercase();
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(u16::from(b));
        }
    }
    match up.as_str() {
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        "TAB" => Some(0x09),
        "SPACE" => Some(0x20),
        _ => None,
    }
}

/// Parsed built-in `Event::ClientAction` ready for execution on the game thread.
#[derive(Clone, Debug, PartialEq)]
pub enum ParsedClientAction {
    Notify(String),
    Teleport([f64; 3]),
    Heal,
    GiveArmor(u8),
    SpawnVehicle(String),
    SetWanted(u8),
    Freeze(bool),
    SetWaypoint(f32, f32),
    SetModel(String),
}

pub fn parse_client_action(action: u8, payload: &[u8]) -> Option<ParsedClientAction> {
    match action {
        client_action::NOTIFY => std::str::from_utf8(payload).ok().map(|s| ParsedClientAction::Notify(s.to_string())),
        client_action::TELEPORT => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            let (x, y, z) = (v["x"].as_f64()?, v["y"].as_f64()?, v["z"].as_f64()?);
            (x.is_finite() && y.is_finite() && z.is_finite()).then_some(ParsedClientAction::Teleport([x, y, z]))
        }
        client_action::HEAL => Some(ParsedClientAction::Heal),
        client_action::GIVE_ARMOR => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            Some(ParsedClientAction::GiveArmor(v["amount"].as_u64()?.min(100) as u8))
        }
        client_action::SPAWN_VEHICLE => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            Some(ParsedClientAction::SpawnVehicle(v["model"].as_str()?.to_string()))
        }
        client_action::SET_WANTED => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            Some(ParsedClientAction::SetWanted(v["level"].as_u64()?.min(6) as u8))
        }
        client_action::FREEZE => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            Some(ParsedClientAction::Freeze(v["on"].as_bool()?))
        }
        client_action::SET_WAYPOINT => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            let (x, y) = (v["x"].as_f64()? as f32, v["y"].as_f64()? as f32);
            (x.is_finite() && y.is_finite()).then_some(ParsedClientAction::SetWaypoint(x, y))
        }
        client_action::SET_MODEL => {
            let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
            Some(ParsedClientAction::SetModel(v["model"].as_str()?.to_string()))
        }
        _ => None,
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use revived_resources::http::{sync_from_server, ResourceHttpServer};
    use revived_resources::{ClientCache, ResourceRegistry};

    #[test]
    fn synced_client_plugin_runs_rpcs_statebags_keybinds_natives_blips_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        let shop = plugins_dir.join("shop");
        std::fs::create_dir_all(shop.join("client")).unwrap();
        std::fs::create_dir_all(shop.join("ui")).unwrap();
        std::fs::write(
            shop.join("plugin.toml"),
            r#"
name = "shop"
version = "1.0.0"
client_scripts = ["client/main.lua"]
ui_page = "ui/index.html"
ui_files = ["ui/**"]
[capabilities]
natives = ["FREEZE_ENTITY_POSITION", "SET_NEW_WAYPOINT"]
ui = true
keybinds = true
"#,
        )
        .unwrap();
        std::fs::write(shop.join("ui/index.html"), "<html>Shop</html>").unwrap();
        std::fs::write(
            shop.join("client/main.lua"),
            r#"
local shopBlip = world.addBlip(100.0, 200.0, 10.0, "Shop", 0x00FFAA)

input.bindKey("E", function()
    ui.show(true)
    ui.setFocus(true, true)
    revived.emitServer("open", { cash = player.state:get("cash") })
end)

revived.onServer("items", function(data)
    ui.send({ type = "items", count = #data.list })
    native.call("FREEZE_ENTITY_POSITION", true)
    native.call("SET_NEW_WAYPOINT", 12.5, 34.5)
end)

ui.onMessage("buy", function(msg)
    revived.emitServer("buy", msg)
end)

-- Calling a native NOT in capabilities.natives must fail cleanly under pcall
local ok, err = pcall(function()
    native.call("SET_CLOCK_TIME", 12, 0, 0)
end)
assert(not ok, "ungranted native should be blocked")
"#,
        )
        .unwrap();

        let registry = Arc::new(ResourceRegistry::load_dir(&plugins_dir).unwrap());
        let token = [0x11; 16];
        let mut srv = ResourceHttpServer::start("127.0.0.1:0", Arc::clone(&registry), token).unwrap();
        let cache = ClientCache::open(tmp.path().join("cache")).unwrap();
        let bundle = sync_from_server(srv.local_addr(), token, registry.manifest_hash, &cache).unwrap();
        srv.stop();

        let mut host = ClientPluginHost::new();
        host.load_bundle(&bundle, VmConfig::client());
        assert_eq!(host.loaded_plugins, vec!["shop"]);

        // Initial load emitted AddBlip + UiCommand::LoadPage
        let init_effects = host.drain_effects();
        assert!(init_effects.iter().any(|e| matches!(e, ClientEffect::AddBlip(b) if b.label == "Shop")));
        assert!(init_effects.iter().any(|e| matches!(
            e,
            ClientEffect::Ui(UiCommand::LoadPage { plugin, entry_path }) if plugin == "shop" && entry_path == "ui/index.html"
        )));

        // Replicated player StateBag
        host.sync_world(ClientWorldSnap { now_us: 1_000_000, local_id: 2, local_pos: Some([1.0, 2.0, 3.0]), peers: vec![] });
        host.apply_state_bag(state_scope::PLAYER, 2, "cash".into(), b"250".to_vec());

        // Press 'E' (0x45)
        assert_eq!(host.bound_vks(), vec![0x45]);
        host.dispatch_key_press(0x45);
        let key_effects = host.drain_effects();
        assert!(key_effects.iter().any(|e| matches!(
            e,
            ClientEffect::Ui(UiCommand::Show { plugin, visible: true }) if plugin == "shop"
        )));
        assert!(key_effects.iter().any(|e| matches!(
            e,
            ClientEffect::EmitRpc { plugin, channel, payload }
                if plugin == "shop" && channel == "open" && payload == br#"{"cash":250}"#
        )));

        // Server RPC -> UI send + allowlisted safe native calls
        host.on_server_rpc("shop", "items", br#"{"list":["a","b"]}"#);
        let rpc_effects = host.drain_effects();
        assert!(rpc_effects.iter().any(|e| matches!(
            e,
            ClientEffect::NativeCall(SafeNativeCall { name: "FREEZE_ENTITY_POSITION", .. })
        )));
        assert!(rpc_effects.iter().any(|e| matches!(
            e,
            ClientEffect::NativeCall(SafeNativeCall { name: "SET_NEW_WAYPOINT", .. })
        )));
        assert!(rpc_effects.iter().any(|e| matches!(
            e,
            ClientEffect::Ui(UiCommand::Send { plugin, .. }) if plugin == "shop"
        )));

        // UI message -> client script -> server RPC
        host.on_ui_message("shop", "buy", br#"{"id":"medkit"}"#);
        assert!(host.drain_effects().iter().any(|e| matches!(
            e,
            ClientEffect::EmitRpc { plugin, channel, payload }
                if plugin == "shop" && channel == "buy" && payload == br#"{"id":"medkit"}"#
        )));

        // Unload cleans up every blip and clears all UIs!
        host.unload_all();
        let cleanup = host.drain_effects();
        assert!(cleanup.iter().any(|e| matches!(e, ClientEffect::RemoveBlip(1))));
        assert!(cleanup.iter().any(|e| matches!(e, ClientEffect::Ui(UiCommand::ClearAll))));
        assert!(host.loaded_plugins.is_empty());
    }

    #[test]
    fn runaway_tick_script_is_circuit_broken_without_freezing() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        let bad = plugins_dir.join("bad");
        std::fs::create_dir_all(bad.join("client")).unwrap();
        std::fs::write(
            bad.join("plugin.toml"),
            "name = \"bad\"\nclient_scripts = [\"client/loop.lua\"]\n",
        )
        .unwrap();
        std::fs::write(bad.join("client/loop.lua"), "revived.onTick(function() while true do end end)").unwrap();

        let registry = Arc::new(ResourceRegistry::load_dir(&plugins_dir).unwrap());
        let token = [1; 16];
        let mut srv = ResourceHttpServer::start("127.0.0.1:0", Arc::clone(&registry), token).unwrap();
        let cache = ClientCache::open(tmp.path().join("cache")).unwrap();
        let bundle = sync_from_server(srv.local_addr(), token, registry.manifest_hash, &cache).unwrap();
        srv.stop();

        let mut cfg = VmConfig::client();
        cfg.max_interrupts = 500;
        let mut host = ClientPluginHost::new();
        host.load_bundle(&bundle, cfg);

        for i in 0..5u64 {
            host.tick(1_000_000 + i * 16_667, 0.016);
        }
        let logs = host.drain_logs();
        assert!(logs.iter().any(|l| l.contains("disabled after 3 consecutive budget overruns")), "logs: {logs:?}");
    }
}
