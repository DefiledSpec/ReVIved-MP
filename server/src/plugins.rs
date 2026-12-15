//! Server-side Luau plugin host (MyVived Phase 1).
//!
//! Loads plugins from `plugins_dir` via [`revived_resources::ResourceRegistry`], executes each plugin's
//! `server_scripts` in an isolated Luau environment ([`revived_script::ScriptVm`]), manages replicated
//! StateBags, dispatches chat commands, lifecycle events, timers, cross-plugin exports, and bidirectional
//! `Event::PluginRpc` / `Event::ClientAction` effects.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use revived_net::proto::{client_action, state_scope, MAX_CHANNEL_NAME, MAX_PLUGIN_NAME, MAX_PLUGIN_PAYLOAD, MAX_STATE_KEY, MAX_STATE_VALUE};
use revived_resources::ResourceRegistry;
use revived_script::mlua::{self, Function, MultiValue, RegistryKey, Table, Value};
use revived_script::{ScriptVm, TimerQueue, VmConfig};

use crate::config::perms::{Role, RolesConfig};

/// Live player snapshot exposed to Luau callbacks during a dispatch call.
#[derive(Clone, Debug)]
pub struct PlayerSnap {
    pub id: u8,
    pub name: String,
    pub pos: Option<[f64; 3]>,
    pub role: Role,
}

/// Outbound effects queued by Luau plugins and drained by [`crate::Server`] immediately after each hook.
#[derive(Clone, Debug, PartialEq)]
pub enum PluginEffect {
    ChatTo { target: u8, text: String },
    BroadcastChat { text: String, except: Option<u8> },
    RpcTo { target: u8, plugin: String, channel: String, payload: Vec<u8> },
    BroadcastRpc { plugin: String, channel: String, payload: Vec<u8>, except: Option<u8> },
    ActionTo { target: u8, action: u8, payload: Vec<u8> },
    StateChanged { scope: u8, target: u16, key: String, value: Vec<u8> },
    SetVoiceRange { target: u8, range_m: f64 },
    SetRadioChannel { target: u8, channel: u16 },
    SetVoiceMuted { target: u8, muted: bool },
}

struct CommandEntry {
    plugin: String,
    perm: Option<String>,
    callback: RegistryKey,
}

struct EventHandler {
    plugin: String,
    callback: RegistryKey,
}

struct SharedState {
    now_us: u64,
    roles: RolesConfig,
    players: BTreeMap<u8, PlayerSnap>,
    /// Replicated StateBag store: `(scope, target, key) -> UTF-8 JSON bytes`.
    state_bags: BTreeMap<(u8, u16, String), Vec<u8>>,
    /// Queued outbound effects waiting to be applied by `Server`.
    outbox: Vec<PluginEffect>,
    /// Deterministic timers registered by plugins.
    timers: TimerQueue,
    /// Cross-plugin exported functions: `(plugin, export_name) -> RegistryKey`.
    exports: BTreeMap<(String, String), RegistryKey>,
    /// Lifecycle & chat event handlers: `event_name -> Vec<EventHandler>`.
    events: BTreeMap<String, Vec<EventHandler>>,
    /// Registered `/command` handlers: lowercase command name -> CommandEntry.
    commands: BTreeMap<String, CommandEntry>,
    /// Incoming client RPC handlers: `(plugin, channel) -> Vec<RegistryKey>`.
    rpc_handlers: BTreeMap<(String, String), Vec<RegistryKey>>,
}

impl SharedState {
    fn new(roles: RolesConfig) -> Self {
        Self {
            now_us: 0,
            roles,
            players: BTreeMap::new(),
            state_bags: BTreeMap::new(),
            outbox: Vec::new(),
            timers: TimerQueue::default(),
            exports: BTreeMap::new(),
            events: BTreeMap::new(),
            commands: BTreeMap::new(),
            rpc_handlers: BTreeMap::new(),
        }
    }
}

/// Hosts all loaded server Luau plugins and the replicated StateBag store.
pub struct PluginHost {
    vm: ScriptVm,
    shared: Arc<Mutex<SharedState>>,
    pub registry: ResourceRegistry,
    pub loaded_plugins: Vec<String>,
}

impl PluginHost {
    /// Creates an empty host (no plugins loaded, StateBags still usable).
    pub fn empty(roles: RolesConfig) -> mlua::Result<Self> {
        let vm = ScriptVm::new(VmConfig::server())?;
        Ok(Self {
            vm,
            shared: Arc::new(Mutex::new(SharedState::new(roles))),
            registry: ResourceRegistry::default(),
            loaded_plugins: Vec::new(),
        })
    }

    /// Loads every plugin in `dir` and executes their `server_scripts`.
    /// Individual plugin load errors are logged rather than crashing the whole server, unless `dir` itself fails.
    pub fn load_dir(dir: &Path, roles: RolesConfig) -> Result<Self, String> {
        let registry = ResourceRegistry::load_dir(dir).map_err(|e| e.to_string())?;
        let mut host = Self::empty(roles).map_err(|e| format!("luau vm init: {e}"))?;
        host.registry = registry;
        host.init_plugins();
        Ok(host)
    }

    fn init_plugins(&mut self) {
        let plugins = self.registry.plugins.clone();
        for plugin in &plugins {
            let name = plugin.manifest.name.clone();
            let res = self.vm.run_guarded(|lua| {
                let env = self.vm.make_plugin_env(&name, &plugin.config)?;
                let api = build_revived_api(lua, &name, Arc::clone(&self.shared))?;
                env.set("revived", api)?;
                for (path, src) in &plugin.server_sources {
                    lua.load(src.as_str())
                        .set_name(format!("@{name}/{path}"))
                        .set_environment(env.clone())
                        .exec()?;
                }
                Ok(())
            });
            match res {
                Ok(()) => {
                    self.loaded_plugins.push(name.clone());
                    self.vm.push_log(format!("plugin loaded: {name} v{}", plugin.manifest.version));
                }
                Err(e) => {
                    self.vm.push_log(format!("plugin {name:?} failed to load: {e}"));
                }
            }
        }
    }

    /// Updates the live player snapshot & server timestamp before running callbacks.
    pub fn sync_context(&self, now_us: u64, players: BTreeMap<u8, PlayerSnap>) {
        if let Ok(mut st) = self.shared.lock() {
            st.now_us = now_us;
            st.players = players;
        }
    }

    /// Returns a snapshot of all current StateBag entries to send to a newly joined player.
    pub fn all_state_bags(&self) -> Vec<(u8, u16, String, Vec<u8>)> {
        self.shared
            .lock()
            .map(|st| {
                st.state_bags
                    .iter()
                    .map(|((scope, target, key), val)| (*scope, *target, key.clone(), val.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Removes all per-player StateBag entries for `player_id` and queues delete notifications.
    pub fn clear_player_state(&self, player_id: u8) {
        if let Ok(mut st) = self.shared.lock() {
            let keys: Vec<(u8, u16, String)> = st
                .state_bags
                .keys()
                .filter(|(scope, target, _)| *scope == state_scope::PLAYER && *target == u16::from(player_id))
                .cloned()
                .collect();
            for k in keys {
                st.state_bags.remove(&k);
                st.outbox.push(PluginEffect::StateChanged {
                    scope: k.0,
                    target: k.1,
                    key: k.2,
                    value: Vec::new(),
                });
            }
        }
    }

    /// Fires `playerJoin` handlers.
    pub fn on_join(&self, player_id: u8) {
        self.fire_player_event("playerJoin", player_id, None);
    }

    /// Fires `playerLeave` handlers.
    pub fn on_leave(&self, player_id: u8, why: &str) {
        self.fire_player_event("playerLeave", player_id, Some(why));
    }

    fn fire_player_event(&self, event: &str, player_id: u8, extra: Option<&str>) {
        let handler_count = self
            .shared
            .lock()
            .ok()
            .and_then(|st| st.events.get(event).map(Vec::len))
            .unwrap_or(0);
        if handler_count == 0 {
            return;
        }
        for idx in 0..handler_count {
            let res = self.vm.run_guarded(|lua| {
                let (plugin, func) = {
                    let st = self.shared.lock().unwrap();
                    let Some(list) = st.events.get(event) else { return Ok(()) };
                    let Some(h) = list.get(idx) else { return Ok(()) };
                    (h.plugin.clone(), lua.registry_value::<Function>(&h.callback)?)
                };
                let player = build_player_table(lua, player_id, &plugin, Arc::clone(&self.shared))?;
                match extra {
                    Some(reason) => func.call::<()>((player, reason))?,
                    None => func.call::<()>(player)?,
                }
                Ok(())
            });
            if let Err(e) = res {
                self.vm.push_log(format!("plugin error in {event}: {e}"));
            }
        }
    }

    /// Fires `chat` handlers. Returns `false` if any plugin cancelled the message.
    pub fn on_chat(&self, player_id: u8, text: &str) -> bool {
        let handler_count = self
            .shared
            .lock()
            .ok()
            .and_then(|st| st.events.get("chat").map(Vec::len))
            .unwrap_or(0);
        let mut allow = true;
        for idx in 0..handler_count {
            let res = self.vm.run_guarded(|lua| {
                let (plugin, func) = {
                    let st = self.shared.lock().unwrap();
                    let Some(list) = st.events.get("chat") else { return Ok(true) };
                    let Some(h) = list.get(idx) else { return Ok(true) };
                    (h.plugin.clone(), lua.registry_value::<Function>(&h.callback)?)
                };
                let player = build_player_table(lua, player_id, &plugin, Arc::clone(&self.shared))?;
                let ret: Value = func.call((player, text))?;
                Ok(!matches!(ret, Value::Boolean(false)))
            });
            match res {
                Ok(false) => allow = false,
                Ok(true) => {}
                Err(e) => self.vm.push_log(format!("plugin error in chat: {e}")),
            }
        }
        allow
    }

    /// Dispatches a `/command args...` chat line if a plugin registered that command.
    /// Returns `true` if the command was handled (even if denied by permission).
    pub fn on_command(&self, player_id: u8, text: &str) -> bool {
        let Some(rest) = text.strip_prefix('/') else { return false };
        let mut parts = rest.split_whitespace();
        let Some(cmd_raw) = parts.next() else { return false };
        let cmd = cmd_raw.to_ascii_lowercase();
        let args: Vec<String> = parts.map(str::to_string).collect();

        let meta = {
            let Ok(st) = self.shared.lock() else { return false };
            let Some(entry) = st.commands.get(&cmd) else { return false };
            let allowed = match &entry.perm {
                None => true,
                Some(node) => st
                    .players
                    .get(&player_id)
                    .is_some_and(|p| st.roles.allows(p.role, node)),
            };
            (entry.plugin.clone(), entry.perm.clone(), allowed)
        };

        if !meta.2 {
            if let Ok(mut st) = self.shared.lock() {
                let perm = meta.1.unwrap_or_default();
                st.outbox.push(PluginEffect::ChatTo {
                    target: player_id,
                    text: format!("You don't have permission ({perm}) to use /{cmd}."),
                });
            }
            return true;
        }

        let res = self.vm.run_guarded(|lua| {
            let func = {
                let st = self.shared.lock().unwrap();
                let Some(entry) = st.commands.get(&cmd) else { return Ok(()) };
                lua.registry_value::<Function>(&entry.callback)?
            };
            let player = build_player_table(lua, player_id, &meta.0, Arc::clone(&self.shared))?;
            let lua_args = lua.create_sequence_from(args)?;
            func.call::<()>((player, lua_args))?;
            Ok(())
        });
        if let Err(e) = res {
            self.vm.push_log(format!("plugin error in /{cmd}: {e}"));
        }
        true
    }

    /// Dispatches an incoming `Event::PluginRpc` from `player_id`.
    pub fn on_client_rpc(&self, player_id: u8, plugin: &str, channel: &str, payload: &[u8]) {
        let count = self
            .shared
            .lock()
            .ok()
            .and_then(|st| st.rpc_handlers.get(&(plugin.to_string(), channel.to_string())).map(Vec::len))
            .unwrap_or(0);
        if count == 0 {
            return;
        }
        for idx in 0..count {
            let res = self.vm.run_guarded(|lua| {
                let func = {
                    let st = self.shared.lock().unwrap();
                    let Some(list) = st.rpc_handlers.get(&(plugin.to_string(), channel.to_string())) else {
                        return Ok(());
                    };
                    let Some(k) = list.get(idx) else { return Ok(()) };
                    lua.registry_value::<Function>(k)?
                };
                let player = build_player_table(lua, player_id, plugin, Arc::clone(&self.shared))?;
                let data = self.vm.json_bytes_to_value(payload)?;
                func.call::<()>((player, data))?;
                Ok(())
            });
            if let Err(e) = res {
                self.vm.push_log(format!("plugin error in rpc {plugin}:{channel}: {e}"));
            }
        }
    }

    /// Advances plugin timers due at or before `now_us`.
    pub fn tick_timers(&self, now_us: u64) {
        let due = match self.shared.lock() {
            Ok(mut st) => {
                st.now_us = now_us;
                st.timers.take_due(now_us)
            }
            Err(_) => return,
        };
        for timer in due {
            let res = self.vm.run_guarded(|lua| {
                let func = lua.registry_value::<Function>(&timer.callback)?;
                func.call::<()>(())
            });
            if let Err(e) = res {
                self.vm.push_log(format!("plugin error in {} timer #{}: {e}", timer.plugin, timer.id));
            }
            if let Some(interval_us) = timer.repeat_interval_us {
                if let Ok(mut st) = self.shared.lock() {
                    st.timers.reschedule(timer.id, timer.plugin, now_us, interval_us, timer.callback);
                }
            } else {
                let _ = self.vm.lua().remove_registry_value(timer.callback);
            }
        }
    }

    /// Drains outbound effects queued by plugin callbacks.
    pub fn drain_effects(&self) -> Vec<PluginEffect> {
        self.shared
            .lock()
            .map(|mut st| std::mem::take(&mut st.outbox))
            .unwrap_or_default()
    }

    /// Drains log/print lines produced by plugins.
    pub fn drain_logs(&self) -> Vec<String> {
        self.vm.drain_logs()
    }
}

fn build_revived_api(lua: &mlua::Lua, plugin_name: &str, shared: Arc<Mutex<SharedState>>) -> mlua::Result<Table> {
    let api = lua.create_table()?;
    api.set("plugin", plugin_name)?;

    // revived.on(event, fn)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "on",
            lua.create_function(move |lua, (event, func): (String, Function)| {
                let key = lua.create_registry_value(func)?;
                sh.lock()
                    .unwrap()
                    .events
                    .entry(event)
                    .or_default()
                    .push(EventHandler { plugin: pname.clone(), callback: key });
                Ok(())
            })?,
        )?;
    }

    // revived.command(name, [opts], fn)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "command",
            lua.create_function(move |lua, (name, second, third): (String, Value, Option<Function>)| {
                let (perm, func) = match (second, third) {
                    (Value::Function(f), None) => (None, f),
                    (Value::Table(opts), Some(f)) => {
                        let perm: Option<String> = opts.get("perm")?;
                        (perm, f)
                    }
                    _ => return Err(mlua::Error::RuntimeError("command(name, [opts], fn) expected".into())),
                };
                let cmd = name.trim_start_matches('/').to_ascii_lowercase();
                if cmd.is_empty() {
                    return Err(mlua::Error::RuntimeError("command name cannot be empty".into()));
                }
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().commands.insert(
                    cmd,
                    CommandEntry { plugin: pname.clone(), perm, callback: key },
                );
                Ok(())
            })?,
        )?;
    }

    // revived.onClient(channel, fn)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "onClient",
            lua.create_function(move |lua, (channel, func): (String, Function)| {
                let key = lua.create_registry_value(func)?;
                sh.lock()
                    .unwrap()
                    .rpc_handlers
                    .entry((pname.clone(), channel))
                    .or_default()
                    .push(key);
                Ok(())
            })?,
        )?;
    }

    // revived.emitClient(player_id, channel, payload)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "emitClient",
            lua.create_function(move |lua, (target, channel, payload): (u8, String, Value)| {
                let bytes = encode_json_bounded(lua, payload, MAX_PLUGIN_PAYLOAD)?;
                sh.lock().unwrap().outbox.push(PluginEffect::RpcTo {
                    target,
                    plugin: truncate_str(&pname, MAX_PLUGIN_NAME),
                    channel: truncate_str(&channel, MAX_CHANNEL_NAME),
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }

    // revived.broadcast(channel, payload)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "broadcast",
            lua.create_function(move |lua, (channel, payload): (String, Value)| {
                let bytes = encode_json_bounded(lua, payload, MAX_PLUGIN_PAYLOAD)?;
                sh.lock().unwrap().outbox.push(PluginEffect::BroadcastRpc {
                    plugin: truncate_str(&pname, MAX_PLUGIN_NAME),
                    channel: truncate_str(&channel, MAX_CHANNEL_NAME),
                    payload: bytes,
                    except: None,
                });
                Ok(())
            })?,
        )?;
    }

    // revived.broadcastChat(text)
    {
        let sh = Arc::clone(&shared);
        api.set(
            "broadcastChat",
            lua.create_function(move |_, text: String| {
                sh.lock().unwrap().outbox.push(PluginEffect::BroadcastChat { text, except: None });
                Ok(())
            })?,
        )?;
    }

    // revived.setTimeout(ms, fn) / setInterval(ms, fn) / clearTimer(id)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "setTimeout",
            lua.create_function(move |lua, (delay_ms, func): (u64, Function)| {
                let key = lua.create_registry_value(func)?;
                let mut st = sh.lock().unwrap();
                let now = st.now_us;
                Ok(st.timers.set_timeout(pname.clone(), now, delay_ms, key))
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "setInterval",
            lua.create_function(move |lua, (interval_ms, func): (u64, Function)| {
                let key = lua.create_registry_value(func)?;
                let mut st = sh.lock().unwrap();
                let now = st.now_us;
                Ok(st.timers.set_interval(pname.clone(), now, interval_ms, key))
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        api.set(
            "clearTimer",
            lua.create_function(move |lua, id: u64| {
                if let Some(key) = sh.lock().unwrap().timers.cancel(id) {
                    let _ = lua.remove_registry_value(key);
                }
                Ok(())
            })?,
        )?;
    }

    // revived.export(name, fn) / revived.call(plugin, name, ...)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "export",
            lua.create_function(move |lua, (name, func): (String, Function)| {
                let key = lua.create_registry_value(func)?;
                sh.lock().unwrap().exports.insert((pname.clone(), name), key);
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        api.set(
            "call",
            lua.create_function(move |lua, (target_plugin, name, args): (String, String, mlua::Variadic<Value>)| {
                let func = {
                    let st = sh.lock().unwrap();
                    let Some(key) = st.exports.get(&(target_plugin.clone(), name.clone())) else {
                        return Err(mlua::Error::RuntimeError(format!(
                            "unknown export {target_plugin}.{name}"
                        )));
                    };
                    lua.registry_value::<Function>(key)?
                };
                let mv = MultiValue::from_vec(args.into_iter().collect());
                func.call::<MultiValue>(mv)
            })?,
        )?;
    }

    // revived.players() / revived.player(id_or_name)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "players",
            lua.create_function(move |lua, ()| {
                let ids: Vec<u8> = sh.lock().unwrap().players.keys().copied().collect();
                let tbl = lua.create_table()?;
                for (idx, id) in ids.into_iter().enumerate() {
                    tbl.set(idx + 1, build_player_table(lua, id, &pname, Arc::clone(&sh))?)?;
                }
                Ok(tbl)
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        api.set(
            "player",
            lua.create_function(move |lua, lookup: Value| {
                let found = {
                    let st = sh.lock().unwrap();
                    match lookup {
                        Value::Integer(id) if (1..=255).contains(&id) => {
                            let id = id as u8;
                            st.players.contains_key(&id).then_some(id)
                        }
                        Value::Number(n) if (1.0..=255.0).contains(&n) => {
                            let id = n as u8;
                            st.players.contains_key(&id).then_some(id)
                        }
                        Value::String(s) => {
                            let needle = s.to_str().map(|s| s.to_string()).unwrap_or_default();
                            st.players.values().find(|p| p.name.eq_ignore_ascii_case(&needle)).map(|p| p.id)
                        }
                        _ => None,
                    }
                };
                match found {
                    Some(id) => Ok(Value::Table(build_player_table(lua, id, &pname, Arc::clone(&sh))?)),
                    None => Ok(Value::Nil),
                }
            })?,
        )?;
    }

    // revived.state (global StateBag)
    api.set("state", build_state_bag_table(lua, state_scope::GLOBAL, 0, shared)?)?;

    Ok(api)
}

fn build_state_bag_table(lua: &mlua::Lua, scope: u8, target: u16, shared: Arc<Mutex<SharedState>>) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "get",
            lua.create_function(move |lua, (_self, key): (Value, String)| {
                let bytes = sh.lock().unwrap().state_bags.get(&(scope, target, key)).cloned();
                match bytes {
                    Some(b) if !b.is_empty() => decode_json(lua, &b),
                    _ => Ok(Value::Nil),
                }
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "set",
            lua.create_function(move |lua, (_self, key, val): (Value, String, Value)| {
                let key = truncate_str(&key, MAX_STATE_KEY);
                let bytes = match val {
                    Value::Nil => Vec::new(),
                    other => encode_json_bounded(lua, other, MAX_STATE_VALUE)?,
                };
                let mut st = sh.lock().unwrap();
                if bytes.is_empty() {
                    st.state_bags.remove(&(scope, target, key.clone()));
                } else {
                    st.state_bags.insert((scope, target, key.clone()), bytes.clone());
                }
                st.outbox.push(PluginEffect::StateChanged { scope, target, key, value: bytes });
                Ok(())
            })?,
        )?;
    }
    Ok(tbl)
}

fn build_player_table(lua: &mlua::Lua, player_id: u8, plugin_name: &str, shared: Arc<Mutex<SharedState>>) -> mlua::Result<Table> {
    let snap = shared.lock().unwrap().players.get(&player_id).cloned();
    let name = snap.as_ref().map(|p| p.name.clone()).unwrap_or_default();
    let tbl = lua.create_table()?;
    tbl.set("id", player_id)?;
    tbl.set("name", name)?;
    tbl.set("state", build_state_bag_table(lua, state_scope::PLAYER, u16::from(player_id), Arc::clone(&shared))?)?;

    // player:pos()
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "pos",
            lua.create_function(move |lua, _self: Value| {
                let pos = sh.lock().unwrap().players.get(&player_id).and_then(|p| p.pos);
                match pos {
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

    // player:role() / player:hasPerm(node)
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "role",
            lua.create_function(move |_, _self: Value| {
                let role = sh.lock().unwrap().players.get(&player_id).map(|p| p.role).unwrap_or(Role::Guest);
                Ok(role.name())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "hasPerm",
            lua.create_function(move |_, (_self, node): (Value, String)| {
                let st = sh.lock().unwrap();
                let allowed = st.players.get(&player_id).is_some_and(|p| st.roles.allows(p.role, &node));
                Ok(allowed)
            })?,
        )?;
    }

    // player:chat(text)
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "chat",
            lua.create_function(move |_, (_self, text): (Value, String)| {
                sh.lock().unwrap().outbox.push(PluginEffect::ChatTo { target: player_id, text });
                Ok(())
            })?,
        )?;
    }

    // player:emit(channel, payload)
    {
        let sh = Arc::clone(&shared);
        let pname = plugin_name.to_string();
        tbl.set(
            "emit",
            lua.create_function(move |lua, (_self, channel, payload): (Value, String, Value)| {
                let bytes = encode_json_bounded(lua, payload, MAX_PLUGIN_PAYLOAD)?;
                sh.lock().unwrap().outbox.push(PluginEffect::RpcTo {
                    target: player_id,
                    plugin: truncate_str(&pname, MAX_PLUGIN_NAME),
                    channel: truncate_str(&channel, MAX_CHANNEL_NAME),
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }

    // Built-in ClientActions: notify, teleport, heal, giveArmor, spawnVehicle, setWanted, freeze, setWaypoint, setModel
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "notify",
            lua.create_function(move |_, (_self, text): (Value, String)| {
                let bytes = truncate_str(&text, MAX_PLUGIN_PAYLOAD).into_bytes();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::NOTIFY,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "teleport",
            lua.create_function(move |_, (_self, x, y, z): (Value, f64, f64, f64)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "x": x, "y": y, "z": z })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::TELEPORT,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "heal",
            lua.create_function(move |_, _self: Value| {
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::HEAL,
                    payload: Vec::new(),
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "giveArmor",
            lua.create_function(move |_, (_self, amount): (Value, u8)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "amount": amount })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::GIVE_ARMOR,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "spawnVehicle",
            lua.create_function(move |_, (_self, model): (Value, String)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "model": model })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::SPAWN_VEHICLE,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "setWanted",
            lua.create_function(move |_, (_self, level): (Value, u8)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "level": level.min(6) })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::SET_WANTED,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "freeze",
            lua.create_function(move |_, (_self, on): (Value, bool)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "on": on })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::FREEZE,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "setWaypoint",
            lua.create_function(move |_, (_self, x, y): (Value, f64, f64)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "x": x, "y": y })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::SET_WAYPOINT,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "setModel",
            lua.create_function(move |_, (_self, model): (Value, String)| {
                let bytes = serde_json::to_vec(&serde_json::json!({ "model": model })).unwrap_or_default();
                sh.lock().unwrap().outbox.push(PluginEffect::ActionTo {
                    target: player_id,
                    action: client_action::SET_MODEL,
                    payload: bytes,
                });
                Ok(())
            })?,
        )?;
    }

    // Phase 4: voice controls (range, radio channel, mute)
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "setVoiceRange",
            lua.create_function(move |_, (_self, range_m): (Value, f64)| {
                let range_m = if range_m.is_finite() { range_m.clamp(1.0, 200.0) } else { 25.0 };
                sh.lock().unwrap().outbox.push(PluginEffect::SetVoiceRange { target: player_id, range_m });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "setRadioChannel",
            lua.create_function(move |_, (_self, channel): (Value, u16)| {
                sh.lock().unwrap().outbox.push(PluginEffect::SetRadioChannel { target: player_id, channel });
                Ok(())
            })?,
        )?;
    }
    {
        let sh = Arc::clone(&shared);
        tbl.set(
            "setVoiceMuted",
            lua.create_function(move |_, (_self, muted): (Value, bool)| {
                sh.lock().unwrap().outbox.push(PluginEffect::SetVoiceMuted { target: player_id, muted });
                Ok(())
            })?,
        )?;
    }

    Ok(tbl)
}

fn encode_json_bounded(lua: &mlua::Lua, value: Value, max: usize) -> mlua::Result<Vec<u8>> {
    use mlua::LuaSerdeExt;
    let json: serde_json::Value = lua.from_value(value)?;
    let bytes = serde_json::to_vec(&json).map_err(|e| mlua::Error::RuntimeError(format!("json encode: {e}")))?;
    if bytes.len() > max {
        return Err(mlua::Error::RuntimeError(format!("payload {} bytes exceeds {max} byte wire limit", bytes.len())));
    }
    Ok(bytes)
}

fn decode_json(lua: &mlua::Lua, bytes: &[u8]) -> mlua::Result<Value> {
    use mlua::LuaSerdeExt;
    let json: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| mlua::Error::RuntimeError(format!("json decode: {e}")))?;
    lua.to_value(&json)
}

fn truncate_str(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
