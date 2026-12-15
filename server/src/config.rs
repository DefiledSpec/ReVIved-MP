//! `revived-server.toml`: flat `key = value` lines (a small TOML subset, no tables or arrays).
//!
//! ```toml
//! port = 7777                 # UDP port
//! bind = "0.0.0.0"            # address to listen on; "127.0.0.1" for loopback tests
//! password = ""               # empty = no password
//! max_players = 16
//! motd = "Welcome to ReVIved"
//! exe_sha256 = ""             # if set, only clients whose larp.exe has this SHA-256 may join
//! clock_start = 720           # game clock at server start, minutes since midnight
//! seconds_per_minute = 2.0    # real seconds per game minute
//! weather = 0                 # weather type hash sent to joiners; 0 = leave the weather alone
//! ambient = false             # B99/A80: share one player's traffic and pedestrians with everyone
//! record = ""                 # B107: folder to record every player's path into ("" = off)
//! pvp = "on"                  # B129: "off", "opt-in", "on" or "teams" (see pvp.rs)
//! name = "My server"          # A139: shown in the launcher's server list (48 characters)
//! description = ""            # A139: 200 characters
//! tags = "freeroam, pvp"      # A139: up to 5 tags of 20 characters, comma-separated
//! lobby = "local"             # A139: "local" (address / VPN), "private" (code), "public" (listed)
//! host = ""                   # B127 (P3.1): roles and permission nodes, see perms.rs:
//! admins = ""                 #   host, admins, moderators, guests = comma-separated names
//! default_role = "player"     #   everyone not named; nodes.<role> = "+node, -node.*" changes a role's nodes
//! ```

use std::fmt;

use revived_net::proto::{info, parse_hex32};

use crate::pvp::Rule;

// B127: declared here, not in lib.rs, while lib.rs is in the lead's status; move the line to lib.rs when wiring.
#[path = "perms.rs"]
pub mod perms;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub port: u16,
    pub bind: String,
    pub password: String,
    pub max_players: u8,
    pub motd: String,
    pub exe_sha256: Option<[u8; 32]>,
    pub clock_start: u16,
    pub seconds_per_minute: f64,
    pub weather: u32,
    /// B99/A80: ambient world sync on (host-authoritative traffic and peds). Off by default.
    pub ambient: bool,
    /// B107: record each player's path into this folder (empty = off).
    pub record: String,
    /// B129: who may hurt whom (players' passive mode works under every rule but `off`).
    pub pvp: Rule,
    /// A139: how the launcher lists this server (see `revived_proto::info`).
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub lobby: u8,
    /// B127 (P3.1): who has which role, and each role's permission nodes.
    pub roles: perms::RolesConfig,
    /// MyVived: directory containing plugin folders (`plugins/*/plugin.toml` or `server.lua`). Empty = disabled.
    pub plugins_dir: String,
    /// MyVived: TCP port for HTTP resource downloads (0 = disabled).
    pub http_port: u16,
    /// MyVived (Phase 4): enable proximity & radio voice relay.
    pub voice: bool,
    /// MyVived (Phase 4): default proximity voice radius in metres.
    pub voice_range_m: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 7777,
            bind: "0.0.0.0".into(),
            password: String::new(),
            max_players: 16,
            motd: String::new(),
            exe_sha256: None,
            clock_start: 720,
            seconds_per_minute: 2.0,
            weather: 0,
            ambient: false,
            record: String::new(),
            pvp: Rule::On,
            name: String::new(),
            description: String::new(),
            tags: Vec::new(),
            lobby: 0,
            roles: perms::RolesConfig::default(),
            plugins_dir: String::new(),
            http_port: 0,
            voice: true,
            voice_range_m: 25.0,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct ConfigError {
    pub line: usize,
    pub msg: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "revived-server.toml line {}: {}", self.line, self.msg)
    }
}

impl std::error::Error for ConfigError {}

/// Strips a `#` comment that isn't inside a quoted string.
fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut esc = false;
    for (i, c) in line.char_indices() {
        match c {
            '\\' if in_str && !esc => {
                esc = true;
                continue;
            }
            '"' if !esc => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
        esc = false;
    }
    line
}

fn unquote(v: &str) -> Option<String> {
    let inner = v.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut c = Config::default();
        for (i, raw) in text.lines().enumerate() {
            let line = i + 1;
            let err = |msg: String| ConfigError { line, msg };
            let body = strip_comment(raw).trim();
            if body.is_empty() {
                continue;
            }
            let (k, v) = body.split_once('=').ok_or_else(|| err("expected key = value".into()))?;
            let (k, v) = (k.trim(), v.trim());
            let string = || unquote(v).ok_or_else(|| err(format!("{k}: expected a \"quoted string\"")));
            fn num<T: std::str::FromStr>(k: &str, v: &str, line: usize) -> Result<T, ConfigError> {
                v.parse().map_err(|_| ConfigError { line, msg: format!("{k}: {v:?} is not a valid number") })
            }
            match k {
                "port" => c.port = num(k, v, line)?,
                "bind" => c.bind = string()?,
                "password" => c.password = string()?,
                "max_players" => {
                    c.max_players = num(k, v, line)?;
                    if !(1..=16).contains(&c.max_players) {
                        return Err(err("max_players must be 1..16".into()));
                    }
                }
                "motd" => c.motd = string()?,
                "name" => c.name = info::clean(&string()?, info::MAX_SERVER_NAME),
                "description" => c.description = info::clean(&string()?, info::MAX_DESCRIPTION),
                "tags" => {
                    c.tags = string()?.split(',').map(|t| info::clean(t, info::MAX_TAG)).filter(|t| !t.is_empty()).take(info::MAX_TAGS).collect();
                }
                "lobby" => {
                    c.lobby = match string()?.as_str() {
                        "local" => info::lobby::LOCAL,
                        "private" => info::lobby::PRIVATE,
                        "public" => info::lobby::PUBLIC,
                        other => return Err(err(format!("lobby: expected \"local\", \"private\" or \"public\", got {other:?}"))),
                    }
                }
                "record" => c.record = string()?,
                "pvp" => {
                    let v = string()?;
                    c.pvp = Rule::parse(&v).ok_or_else(|| err(format!("pvp: expected \"off\", \"opt-in\", \"on\" or \"teams\", got {v:?}")))?;
                }
                "exe_sha256" => {
                    let s = string()?;
                    c.exe_sha256 = if s.is_empty() {
                        None
                    } else {
                        Some(parse_hex32(&s).ok_or_else(|| err("exe_sha256: expected 64 hex digits".into()))?)
                    };
                }
                "clock_start" => {
                    c.clock_start = num(k, v, line)?;
                    if c.clock_start >= 1440 {
                        return Err(err("clock_start must be 0..1439".into()));
                    }
                }
                "seconds_per_minute" => {
                    c.seconds_per_minute = num(k, v, line)?;
                    if c.seconds_per_minute.is_nan() || c.seconds_per_minute <= 0.0 {
                        return Err(err("seconds_per_minute must be above 0".into()));
                    }
                }
                "weather" => c.weather = num(k, v, line)?,
                "ambient" => {
                    c.ambient = match v {
                        "true" => true,
                        "false" => false,
                        _ => return Err(err(format!("ambient: expected true or false, got {v:?}"))),
                    }
                }
                "plugins_dir" => c.plugins_dir = string()?,
                "http_port" => c.http_port = num(k, v, line)?,
                "voice" => {
                    c.voice = match v {
                        "true" => true,
                        "false" => false,
                        _ => return Err(err(format!("voice: expected true or false, got {v:?}"))),
                    }
                }
                "voice_range_m" => {
                    c.voice_range_m = num(k, v, line)?;
                    if !c.voice_range_m.is_finite() || !(1.0..=200.0).contains(&c.voice_range_m) {
                        return Err(err("voice_range_m must be 1..200".into()));
                    }
                }
                k if perms::RolesConfig::is_key(k) => {
                    c.roles.set(k, &string()?).map_err(err)?;
                }
                _ => return Err(err(format!("unknown key {k:?}"))),
            }
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_every_key() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        let c = Config::parse(
            r#"
            # test server
            port = 7001
            bind = "127.0.0.1"
            password = "p#w \"x\""   # hash inside quotes is kept
            max_players = 4
            motd = "hi"
            exe_sha256 = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
            clock_start = 90
            seconds_per_minute = 0.5
            weather = 12345
            ambient = true
            pvp = "teams"
            "#,
        )
        .unwrap();
        assert_eq!(c.port, 7001);
        assert_eq!(c.bind, "127.0.0.1");
        assert_eq!(c.password, "p#w \"x\"");
        assert_eq!(c.max_players, 4);
        assert_eq!(c.exe_sha256.unwrap()[0], 0xba);
        assert_eq!((c.clock_start, c.seconds_per_minute, c.weather), (90, 0.5, 12345));
        assert!(c.ambient);
        assert_eq!(c.pvp, Rule::Teams);
        assert!(Config::parse("ambient = yes").is_err());
        assert!(Config::parse("pvp = \"sometimes\"").is_err());
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(Config::parse("port = 7777\nport = x").unwrap_err().line, 2);
        assert_eq!(Config::parse("nope = 1").unwrap_err().line, 1);
        assert_eq!(Config::parse("password = bare").unwrap_err().line, 1);
        assert_eq!(Config::parse("max_players = 0").unwrap_err().line, 1);
        assert_eq!(Config::parse("exe_sha256 = \"12\"").unwrap_err().line, 1);
        assert_eq!(Config::parse("port").unwrap_err().line, 1);
    }

    #[test]
    fn roles_keys() {
        let c = Config::parse("host = \"Owner\"\nadmins = \"a, b\"\ndefault_role = \"guest\"\nnodes.guest = \"trainer.self.heal\"").unwrap();
        assert_eq!(c.roles.role_of("owner"), perms::Role::Host);
        assert_eq!(c.roles.role_of("B"), perms::Role::Admin);
        assert_eq!(c.roles.role_of("x"), perms::Role::Guest);
        assert!(c.roles.allows(perms::Role::Guest, "trainer.self.heal"));
        assert_eq!(Config::parse("x = 1\nnodes.player = \"trainer.fly\"").unwrap_err().line, 1);
        assert_eq!(Config::parse("nodes.player = \"trainer.fly\"").unwrap_err().line, 1);
        assert!(Config::parse("admins = bare").is_err());
    }

    #[test]
    fn listing_keys() {
        let c = Config::parse("name = \"Vice nights\"\ndescription = \"chill\"\ntags = \"freeroam, pvp ,, crime,a,b,c\"\nlobby = \"private\"").unwrap();
        assert_eq!(c.name, "Vice nights");
        assert_eq!(c.tags, vec!["freeroam", "pvp", "crime", "a", "b"]);
        assert_eq!(c.lobby, info::lobby::PRIVATE);
        assert!(Config::parse("lobby = \"open\"").is_err());
    }
}
