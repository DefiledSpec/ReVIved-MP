//! revived.dll, the ReVIved client mod, loaded by larp's `mods\` loader.
//!
//! - `core/`    DLL entry under larp, hooks, game-thread tick, mailboxes, config, log  (Agent B, B92)
//! - `game/`    the real `GameApi`: addresses, readers, puppets, vehicles             (Agent A; trait owned by B)
//! - `overlay/` Present hook (B), tags, list, chat, connect box                       (Agent A, A67)

pub mod core;
pub mod game;
pub mod overlay;
pub mod plugins;
pub mod ui;
pub mod voice;
