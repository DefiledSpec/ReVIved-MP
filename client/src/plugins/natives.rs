//! Typed allowlist of GTA VI natives callable from sandboxed client Luau scripts.
//!
//! Why a typed allowlist:
//! - GTA VI entity handles are 16-byte GUIDs (`{u64 lo, u64 hi}`) and `Vec3` is 16-byte padded, not
//!   GTA V's 32-bit ints (see `docs/findings/a76-scripthookvi.md`).
//! - Untrusted server scripts must never pass arbitrary pointers, forge entity handles, or call
//!   memory/pool-corrupting natives.
//! - Each entry below names a verified hash already used by ReVIved, declares its exact parameter
//!   types, and resolves `"self"` / `"vehicle"` handles safely on the game thread.

use revived_resources::Capabilities;
use revived_script::mlua::{self, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamKind {
    /// Local player's ped handle (injected automatically; Lua passes no raw handle or passes `"self"`).
    LocalPed,
    /// Local player's current vehicle handle (injected automatically).
    LocalVeh,
    /// 3D world vector `{ x, y, z }` or 3 floats.
    Vec3,
    F32,
    I32,
    U32,
    Bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnKind {
    Void,
    Bool,
    I32,
    F32,
}

#[derive(Clone, Copy, Debug)]
pub struct NativeSpec {
    pub name: &'static str,
    pub hash: u64,
    pub params: &'static [ParamKind],
    pub ret: ReturnKind,
}

/// Verified GTA VI 1.0.2.1 natives safe to expose to plugins that declare them in `capabilities.natives`.
pub const ALLOWLIST: &[NativeSpec] = &[
    NativeSpec {
        name: "SET_ENTITY_HEADING",
        hash: 0xBA3B_9AE4_30D4_63F9,
        params: &[ParamKind::LocalPed, ParamKind::F32],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_ENTITY_VELOCITY",
        hash: 0x9169_2E90_E366_4484,
        params: &[ParamKind::LocalPed, ParamKind::Vec3],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "FREEZE_ENTITY_POSITION",
        hash: 0x294E_68AB_8261_0485,
        params: &[ParamKind::LocalPed, ParamKind::Bool],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_ENTITY_INVINCIBLE",
        hash: 0x3BD9_0347_5A3C_78C9,
        params: &[ParamKind::LocalPed, ParamKind::Bool],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "CLEAR_PED_TASKS_IMMEDIATELY",
        hash: 0x8A09_47B3_918C_D635,
        params: &[ParamKind::LocalPed],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "RESET_PED_STAMINA",
        hash: 0x38FC_39F2_C9AE_C500,
        params: &[ParamKind::LocalPed],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_PED_MOVE_RATE_OVERRIDE",
        hash: 0x5AF5_C62E_F7A4_07F0,
        params: &[ParamKind::LocalPed, ParamKind::F32],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "RESET_PED_MOVE_RATE_OVERRIDE",
        hash: 0xA61F_8F08_4BE6_748A,
        params: &[ParamKind::LocalPed],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_PED_ARMOUR_IN_SLOT",
        hash: 0xC335_7AF4_A6E5_DEC9,
        params: &[ParamKind::LocalPed, ParamKind::I32, ParamKind::I32],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_NEW_WAYPOINT",
        hash: 0x43D5_F41A_ED04_7FF0,
        params: &[ParamKind::F32, ParamKind::F32],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_CLOCK_TIME",
        hash: 0x04D2_1127_C5AD_3A60,
        params: &[ParamKind::I32, ParamKind::I32, ParamKind::I32],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_WEATHER_TYPE",
        hash: 0x01F6_A4A5_A6E8_B0E5,
        params: &[ParamKind::U32],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "DISABLE_CONTROL_ACTION",
        hash: 0xF863_0943_0166_4992,
        params: &[ParamKind::I32, ParamKind::I32, ParamKind::Bool],
        ret: ReturnKind::Void,
    },
    NativeSpec {
        name: "SET_VEHICLE_FIXED",
        hash: 0x562E_51A9_867E_ED7D,
        params: &[ParamKind::LocalVeh],
        ret: ReturnKind::Void,
    },
];

#[derive(Clone, Debug, PartialEq)]
pub enum NativeArg {
    LocalPed,
    LocalVeh,
    Vec3([f32; 3]),
    F32(f32),
    I32(i32),
    U32(u32),
    Bool(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SafeNativeCall {
    pub name: &'static str,
    pub hash: u64,
    pub args: Vec<NativeArg>,
    pub ret: ReturnKind,
}

/// Finds an allowlisted native by uppercase name.
pub fn lookup(name: &str) -> Option<&'static NativeSpec> {
    ALLOWLIST.iter().find(|s| s.name.eq_ignore_ascii_case(name))
}

/// True if `caps` explicitly grants `name` (or `"*"` wildcard).
pub fn is_permitted(caps: &Capabilities, name: &str) -> bool {
    caps.natives
        .iter()
        .any(|g| g == "*" || g.eq_ignore_ascii_case(name))
}

/// Validates capability + allowlist + argument types and builds a [`SafeNativeCall`].
///
/// For `ParamKind::LocalPed` and `ParamKind::LocalVeh`, the handle is injected automatically so
/// Lua scripts pass only the remaining parameters (e.g. `native.call("FREEZE_ENTITY_POSITION", true)`).
pub fn build_call(caps: &Capabilities, name: &str, lua_args: &[Value]) -> mlua::Result<SafeNativeCall> {
    let Some(spec) = lookup(name) else {
        return Err(mlua::Error::RuntimeError(format!("native {name:?} is not in the safe allowlist")));
    };
    if !is_permitted(caps, spec.name) {
        return Err(mlua::Error::RuntimeError(format!(
            "plugin lacks capability for native {:?}",
            spec.name
        )));
    }

    let mut out = Vec::with_capacity(spec.params.len());
    let mut idx = 0usize;
    for &kind in spec.params {
        match kind {
            ParamKind::LocalPed => out.push(NativeArg::LocalPed),
            ParamKind::LocalVeh => out.push(NativeArg::LocalVeh),
            ParamKind::Bool => {
                let v = lua_args.get(idx).ok_or_else(|| missing_arg(spec.name, idx))?;
                idx += 1;
                let Value::Boolean(b) = v else {
                    return Err(bad_arg(spec.name, idx - 1, "boolean"));
                };
                out.push(NativeArg::Bool(*b));
            }
            ParamKind::F32 => {
                let v = lua_args.get(idx).ok_or_else(|| missing_arg(spec.name, idx))?;
                idx += 1;
                let f = as_f32(v).ok_or_else(|| bad_arg(spec.name, idx - 1, "finite number"))?;
                out.push(NativeArg::F32(f));
            }
            ParamKind::I32 => {
                let v = lua_args.get(idx).ok_or_else(|| missing_arg(spec.name, idx))?;
                idx += 1;
                let i = as_i32(v).ok_or_else(|| bad_arg(spec.name, idx - 1, "integer"))?;
                out.push(NativeArg::I32(i));
            }
            ParamKind::U32 => {
                let v = lua_args.get(idx).ok_or_else(|| missing_arg(spec.name, idx))?;
                idx += 1;
                let u = as_u32(v).ok_or_else(|| bad_arg(spec.name, idx - 1, "u32"))?;
                out.push(NativeArg::U32(u));
            }
            ParamKind::Vec3 => {
                let v = lua_args.get(idx).ok_or_else(|| missing_arg(spec.name, idx))?;
                idx += 1;
                let Value::Table(t) = v else {
                    return Err(bad_arg(spec.name, idx - 1, "{x, y, z} table"));
                };
                let x: f32 = t.get("x")?;
                let y: f32 = t.get("y")?;
                let z: f32 = t.get("z")?;
                if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                    return Err(bad_arg(spec.name, idx - 1, "finite {x, y, z}"));
                }
                out.push(NativeArg::Vec3([x, y, z]));
            }
        }
    }
    if idx != lua_args.len() {
        return Err(mlua::Error::RuntimeError(format!(
            "native {} expected {} argument(s), got {}",
            spec.name,
            idx,
            lua_args.len()
        )));
    }

    Ok(SafeNativeCall {
        name: spec.name,
        hash: spec.hash,
        args: out,
        ret: spec.ret,
    })
}

fn missing_arg(name: &str, idx: usize) -> mlua::Error {
    mlua::Error::RuntimeError(format!("native {name}: missing argument #{}", idx + 1))
}

fn bad_arg(name: &str, idx: usize, want: &str) -> mlua::Error {
    mlua::Error::RuntimeError(format!("native {name}: argument #{} must be {want}", idx + 1))
}

fn as_f32(v: &Value) -> Option<f32> {
    let f = match *v {
        Value::Integer(i) => i as f32,
        Value::Number(n) => n as f32,
        _ => return None,
    };
    f.is_finite().then_some(f)
}

fn as_i32(v: &Value) -> Option<i32> {
    match *v {
        Value::Integer(i) => i32::try_from(i).ok(),
        Value::Number(n) if n.is_finite() => Some(n as i32),
        _ => None,
    }
}

fn as_u32(v: &Value) -> Option<u32> {
    match *v {
        Value::Integer(i) => u32::try_from(i).ok(),
        Value::Number(n) if n.is_finite() && n >= 0.0 && n <= u32::MAX as f64 => Some(n as u32),
        _ => None,
    }
}
