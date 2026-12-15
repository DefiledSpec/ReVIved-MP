//! Shared Luau scripting runtime for both server plugins (Phase 1) and sandboxed client scripts (Phase 2).
//!
//! Features:
//! - Luau sandbox (`lua.sandbox(true)`) + configurable memory limit.
//! - Interrupt-based execution budget guard (stops infinite loops or frame-budget overruns cleanly).
//! - Deterministic `TimerQueue` driven by caller-supplied microsecond timestamps (`now_us`).
//! - JSON ↔ Luau value conversion for RPC payloads, `config.json`, and StateBags.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub use mlua;
use mlua::{Lua, LuaSerdeExt, RegistryKey, Table, Value, VmState};

/// Configuration for a [`ScriptVm`].
#[derive(Clone, Debug)]
pub struct VmConfig {
    /// Hard heap limit for the Luau VM in bytes (0 = unlimited).
    pub memory_limit: usize,
    /// Maximum wall-clock microseconds a single call may execute before raising a budget error.
    /// `None` disables the time guard.
    pub call_budget_us: Option<u64>,
    /// Maximum interrupt ticks per call (~thousands of VM ops) as a deterministic fallback guard.
    pub max_interrupts: u64,
    /// Enable Luau's built-in sandbox mode (read-only built-in libraries, isolated globals).
    pub sandbox: bool,
}

impl VmConfig {
    /// Defaults for server-side plugins.
    pub fn server() -> Self {
        Self {
            memory_limit: 64 * 1024 * 1024,
            call_budget_us: Some(50_000), // 50 ms guard against runaway server scripts
            max_interrupts: 2_000_000,
            sandbox: true,
        }
    }

    /// Defaults for untrusted client-side scripts running on the game thread.
    pub fn client() -> Self {
        Self {
            memory_limit: 16 * 1024 * 1024,
            call_budget_us: Some(250), // <= 0.25 ms to stay within ReVIved's 0.3 ms frame budget
            max_interrupts: 50_000,
            sandbox: true,
        }
    }
}

struct GuardState {
    armed: AtomicBool,
    ticks: AtomicU64,
    max_ticks: u64,
    budget_us: Option<u64>,
    started: Mutex<Option<Instant>>,
}

/// A sandboxed Luau VM with captured log output and per-call execution guards.
pub struct ScriptVm {
    lua: Lua,
    guard: Arc<GuardState>,
    logs: Arc<Mutex<Vec<String>>>,
}

impl ScriptVm {
    pub fn new(cfg: VmConfig) -> mlua::Result<Self> {
        let lua = Lua::new();
        if cfg.memory_limit > 0 {
            lua.set_memory_limit(cfg.memory_limit)?;
        }
        if cfg.sandbox {
            lua.sandbox(true)?;
        }

        let guard = Arc::new(GuardState {
            armed: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            max_ticks: cfg.max_interrupts,
            budget_us: cfg.call_budget_us,
            started: Mutex::new(None),
        });

        let g = Arc::clone(&guard);
        lua.set_interrupt(move |_| {
            if !g.armed.load(Ordering::Relaxed) {
                return Ok(VmState::Continue);
            }
            let n = g.ticks.fetch_add(1, Ordering::Relaxed) + 1;
            if g.max_ticks > 0 && n > g.max_ticks {
                return Err(mlua::Error::RuntimeError("script exceeded instruction budget".into()));
            }
            // Only check wall clock every 256 interrupts to keep overhead negligible.
            if n & 0xFF == 0 {
                if let Some(limit_us) = g.budget_us {
                    if let Ok(st) = g.started.try_lock() {
                        if let Some(t0) = *st {
                            if t0.elapsed().as_micros() as u64 > limit_us {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "script exceeded {limit_us} us time budget"
                                )));
                            }
                        }
                    }
                }
            }
            Ok(VmState::Continue)
        });

        let logs = Arc::new(Mutex::new(Vec::new()));
        Ok(Self { lua, guard, logs })
    }

    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    /// Runs `f` inside the VM with the execution budget guard armed.
    pub fn run_guarded<T>(&self, f: impl FnOnce(&Lua) -> mlua::Result<T>) -> mlua::Result<T> {
        self.guard.ticks.store(0, Ordering::Relaxed);
        if let Ok(mut st) = self.guard.started.lock() {
            *st = Some(Instant::now());
        }
        self.guard.armed.store(true, Ordering::Relaxed);
        let res = f(&self.lua);
        self.guard.armed.store(false, Ordering::Relaxed);
        res
    }

    /// Builds an isolated environment table for a single plugin, inheriting Luau's safe globals,
    /// a prefixed `print(...)` captured into [`Self::drain_logs`], and the plugin's `config` table.
    pub fn make_plugin_env(&self, plugin_name: &str, config: &serde_json::Value) -> mlua::Result<Table> {
        let env = self.lua.create_table()?;
        let mt = self.lua.create_table()?;
        mt.set("__index", self.lua.globals())?;
        env.set_metatable(Some(mt));

        let logs = Arc::clone(&self.logs);
        let tag = plugin_name.to_string();
        let print_fn = self.lua.create_function(move |_, args: mlua::Variadic<Value>| {
            let parts: Vec<String> = args.into_iter().map(format_lua_value).collect();
            if let Ok(mut q) = logs.lock() {
                if q.len() < 512 {
                    q.push(format!("[{tag}] {}", parts.join("\t")));
                }
            }
            Ok(())
        })?;
        env.set("print", print_fn)?;

        let cfg_val = self.lua.to_value(config)?;
        env.set("config", cfg_val)?;
        Ok(env)
    }

    /// Drains any lines printed by plugins since the last drain.
    pub fn drain_logs(&self) -> Vec<String> {
        self.logs.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// Appends a diagnostic/error line to the VM log buffer.
    pub fn push_log(&self, line: String) {
        if let Ok(mut q) = self.logs.lock() {
            if q.len() < 512 {
                q.push(line);
            }
        }
    }

    /// Serializes a Luau value to UTF-8 JSON bytes (for RPCs and StateBags).
    pub fn value_to_json_bytes(&self, value: Value) -> mlua::Result<Vec<u8>> {
        let json: serde_json::Value = self.lua.from_value(value)?;
        serde_json::to_vec(&json).map_err(|e| mlua::Error::RuntimeError(format!("json encode: {e}")))
    }

    /// Deserializes UTF-8 JSON bytes into a Luau value (`nil` if empty).
    pub fn json_bytes_to_value(&self, bytes: &[u8]) -> mlua::Result<Value> {
        if bytes.is_empty() {
            return Ok(Value::Nil);
        }
        let json: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| mlua::Error::RuntimeError(format!("json decode: {e}")))?;
        self.lua.to_value(&json)
    }
}

fn format_lua_value(v: Value) -> String {
    match v {
        Value::Nil => "nil".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.to_str().map(|s| s.to_string()).unwrap_or_else(|_| "<bytes>".into()),
        other => format!("{other:?}"),
    }
}

/// A deterministic timer scheduler keyed by caller-provided `now_us`.
#[derive(Default)]
pub struct TimerQueue {
    next_id: u64,
    entries: Vec<TimerEntry>,
}

struct TimerEntry {
    id: u64,
    plugin: String,
    due_us: u64,
    interval_us: Option<u64>,
    callback: RegistryKey,
}

pub struct DueTimer {
    pub id: u64,
    pub plugin: String,
    pub callback: RegistryKey,
    pub repeat_interval_us: Option<u64>,
}

impl TimerQueue {
    /// Schedules a one-shot timer after `delay_ms` milliseconds.
    pub fn set_timeout(&mut self, plugin: String, now_us: u64, delay_ms: u64, callback: RegistryKey) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.entries.push(TimerEntry {
            id,
            plugin,
            due_us: now_us.saturating_add(delay_ms.saturating_mul(1_000)),
            interval_us: None,
            callback,
        });
        id
    }

    /// Schedules a repeating timer every `interval_ms` milliseconds (minimum 10 ms).
    pub fn set_interval(&mut self, plugin: String, now_us: u64, interval_ms: u64, callback: RegistryKey) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let step_us = interval_ms.max(10).saturating_mul(1_000);
        self.entries.push(TimerEntry {
            id,
            plugin,
            due_us: now_us.saturating_add(step_us),
            interval_us: Some(step_us),
            callback,
        });
        id
    }

    /// Cancels a timer by id, returning its registry key so the caller can remove it from the Lua registry.
    pub fn cancel(&mut self, id: u64) -> Option<RegistryKey> {
        let pos = self.entries.iter().position(|e| e.id == id)?;
        Some(self.entries.remove(pos).callback)
    }

    /// Re-inserts a repeating timer returned by [`Self::take_due`] for its next firing.
    pub fn reschedule(&mut self, id: u64, plugin: String, now_us: u64, interval_us: u64, callback: RegistryKey) {
        self.entries.push(TimerEntry {
            id,
            plugin,
            due_us: now_us.saturating_add(interval_us),
            interval_us: Some(interval_us),
            callback,
        });
    }

    /// Pops every timer due at or before `now_us`.
    pub fn take_due(&mut self, now_us: u64) -> Vec<DueTimer> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].due_us <= now_us {
                let e = self.entries.remove(i);
                ready.push(DueTimer {
                    id: e.id,
                    plugin: e.plugin,
                    callback: e.callback,
                    repeat_interval_us: e.interval_us,
                });
            } else {
                i += 1;
            }
        }
        ready
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_isolates_plugins_and_captures_print_and_config() {
        let vm = ScriptVm::new(VmConfig::server()).unwrap();
        let env_a = vm.make_plugin_env("alpha", &serde_json::json!({"rate": 5})).unwrap();
        let env_b = vm.make_plugin_env("beta", &serde_json::json!({"rate": 9})).unwrap();

        vm.run_guarded(|lua| {
            lua.load("secret = 42; print('rate=' .. tostring(config.rate))")
                .set_environment(env_a.clone())
                .exec()?;
            let seen: Value = lua
                .load("return secret, config.rate")
                .set_environment(env_b.clone())
                .eval()?;
            assert!(matches!(seen, Value::Nil));
            let rate: i64 = lua.load("return config.rate").set_environment(env_b).eval()?;
            assert_eq!(rate, 9);
            Ok(())
        })
        .unwrap();

        assert_eq!(vm.drain_logs(), vec!["[alpha] rate=5"]);
    }

    #[test]
    fn infinite_loop_is_aborted_by_budget_guard() {
        let mut cfg = VmConfig::client();
        cfg.max_interrupts = 500;
        let vm = ScriptVm::new(cfg).unwrap();
        let err = vm
            .run_guarded(|lua| lua.load("while true do end").exec())
            .expect_err("runaway loop must fail");
        assert!(err.to_string().contains("budget"), "unexpected error: {err}");
    }

    #[test]
    fn json_round_trips_luau_tables() {
        let vm = ScriptVm::new(VmConfig::server()).unwrap();
        let bytes = vm
            .run_guarded(|lua| {
                let v: Value = lua.load("return { ok = true, cash = 250, tag = 'vip' }").eval()?;
                vm.value_to_json_bytes(v)
            })
            .unwrap();
        let val = vm.json_bytes_to_value(&bytes).unwrap();
        let tbl = val.as_table().unwrap();
        assert_eq!(tbl.get::<bool>("ok").unwrap(), true);
        assert_eq!(tbl.get::<i64>("cash").unwrap(), 250);
        assert_eq!(tbl.get::<String>("tag").unwrap(), "vip");
    }

    #[test]
    fn timer_queue_fires_deterministically() {
        let vm = ScriptVm::new(VmConfig::server()).unwrap();
        let mut q = TimerQueue::default();
        let f1 = vm.lua().create_registry_value(vm.lua().create_function(|_, ()| Ok(())).unwrap()).unwrap();
        let f2 = vm.lua().create_registry_value(vm.lua().create_function(|_, ()| Ok(())).unwrap()).unwrap();
        let id1 = q.set_timeout("a".into(), 1_000_000, 500, f1);
        let id2 = q.set_interval("b".into(), 1_000_000, 100, f2);
        assert!(q.take_due(1_050_000).is_empty());
        let due = q.take_due(1_100_000);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id2);
        assert_eq!(due[0].repeat_interval_us, Some(100_000));
        assert!(q.cancel(id1).is_some());
        assert!(q.take_due(2_000_000).is_empty());
    }
}
