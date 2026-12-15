//! revived-server: UDP relay and session owner. Owner: Agent B (B91).
//!
//! ```text
//! revived-server [--config revived-server.toml] [--port N] [--bind ADDR] [--password PW] [--ambient] [--record DIR] [--pvp off|opt-in|on|teams]
//! ```
//! With no `--config`, `revived-server.toml` next to the working directory is read if it exists.
//! Logs go to stdout, one line each, prefixed with seconds since start.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use revived_net::Socket;
use revived_server::record::{Rec, Recorder};
use revived_server::{Config, LogLine, Server, TICK_US};

const USAGE: &str = "usage: revived-server [--config FILE] [--port N] [--bind ADDR] [--password PW] [--ambient] [--record DIR] [--pvp off|opt-in|on|teams] [--plugins DIR] [--http-port N]";

static STOP: AtomicBool = AtomicBool::new(false);

fn version() -> [u16; 3] {
    let v: Vec<u16> = env!("CARGO_PKG_VERSION").split('.').map(|x| x.parse().unwrap_or(0)).collect();
    [v[0], v[1], v[2]]
}

fn load_config(args: &[String]) -> Result<Config, String> {
    let mut path = None;
    let mut over: Vec<(&str, &str)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let val = || args.get(i + 1).map(|s| s.as_str()).ok_or(format!("{flag} needs a value\n{USAGE}"));
        match flag {
            "--config" => path = Some(val()?.to_string()),
            // B99: switch ambient sync on (takes no value).
            "--ambient" => {
                over.push((flag, "true"));
                i += 1;
                continue;
            }
            "--port" | "--bind" | "--password" | "--record" | "--pvp" | "--plugins" | "--http-port" => over.push((flag, val()?)),
            "-h" | "--help" => return Err(USAGE.into()),
            _ => return Err(format!("unknown argument {flag:?}\n{USAGE}")),
        }
        i += 2;
    }
    let mut cfg = match &path {
        Some(p) => {
            let text = std::fs::read_to_string(p).map_err(|e| format!("can't read {p}: {e}"))?;
            Config::parse(&text).map_err(|e| e.to_string())?
        }
        None => match std::fs::read_to_string("revived-server.toml") {
            Ok(text) => Config::parse(&text).map_err(|e| e.to_string())?,
            Err(_) => Config::default(),
        },
    };
    for (flag, v) in over {
        match flag {
            "--port" => cfg.port = v.parse().map_err(|_| format!("--port: {v:?} is not a port"))?,
            "--bind" => cfg.bind = v.to_string(),
            "--password" => cfg.password = v.to_string(),
            "--record" => cfg.record = v.to_string(),
            "--pvp" => cfg.pvp = revived_server::pvp::Rule::parse(v).ok_or(format!("--pvp: {v:?} is not off, opt-in, on or teams"))?,
            "--plugins" => cfg.plugins_dir = v.to_string(),
            "--http-port" => cfg.http_port = v.parse().map_err(|_| format!("--http-port: {v:?} is not a port"))?,
            "--ambient" => cfg.ambient = true,
            _ => unreachable!(),
        }
    }
    Ok(cfg)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match load_config(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let mut sock = match Socket::bind(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("can't listen on udp {addr}: {e}");
            return ExitCode::from(1);
        }
    };
    let start = Instant::now();
    let now_us = || start.elapsed().as_micros() as u64;
    let log = |msg: String| println!("[{:9.3}] {msg}", start.elapsed().as_secs_f64());
    log(format!(
        "revived-server {} listening on udp {} (proto {}, max {} players, password {}, build check {})",
        env!("CARGO_PKG_VERSION"),
        sock.local_addr().map(|a| a.to_string()).unwrap_or(addr),
        revived_net::proto::PROTO,
        cfg.max_players,
        if cfg.password.is_empty() { "off" } else { "on" },
        if cfg.exe_sha256.is_some() { "on" } else { "off" },
    ));
    let _ = stdin_quit();
    let mut rec = match Recording::start(&cfg.record, now_us()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    if let Some(r) = &rec {
        log(format!("recording every player's path into {} (B107)", r.dir.display()));
    }
    let mut server = Server::new(cfg, version());
    let mut http_server = if server.config().http_port > 0 && server.resource_registry().has_client_assets() {
        let http_addr = format!("{}:{}", server.config().bind, server.config().http_port);
        match revived_resources::http::ResourceHttpServer::start(
            &http_addr,
            std::sync::Arc::new(server.resource_registry().clone()),
            server.resource_token(),
        ) {
            Ok(h) => {
                log(format!(
                    "resource http listening on tcp {} ({} client blobs)",
                    h.local_addr(),
                    server.resource_registry().blob_count()
                ));
                Some(h)
            }
            Err(e) => {
                log(format!("resource http disabled ({http_addr}): {e}"));
                None
            }
        }
    } else {
        None
    };
    let send = |sock: &Socket, out: Vec<(revived_net::proto::Packet, SocketAddr)>| {
        for (p, to) in out {
            if let Err(e) = sock.send(&p, to) {
                // Over-size or a dead address: worth a line, never fatal.
                println!("[{:9.3}] send to {to} failed: {e}", start.elapsed().as_secs_f64());
            }
        }
    };
    let mut next_tick = now_us();
    let mut next_status = 60_000_000;
    let (mut query_window, mut query_seen): ((u64, u32), Vec<SocketAddr>) = ((0, 0), Vec::new());
    while !STOP.load(Ordering::Relaxed) {
        loop {
            match sock.recv() {
                Ok(Some((p, from))) => {
                    let out = server.handle(p, from, now_us());
                    send(&sock, out);
                }
                Ok(None) => break,
                Err(e) => {
                    log(format!("recv error: {e}"));
                    break;
                }
            }
        }
        // A139: status queries (the launcher's server list), at most 20 answers a second in all, one per address
        // per second.
        if !sock.queries.is_empty() {
            let t = now_us();
            if t.saturating_sub(query_window.0) >= 1_000_000 {
                query_window = (t, 0);
                query_seen.clear();
            }
            let info = server.info(t);
            for (nonce, from) in std::mem::take(&mut sock.queries) {
                if query_window.1 >= 20 || query_seen.contains(&from) {
                    continue;
                }
                query_window.1 += 1;
                query_seen.push(from);
                let _ = sock.send_raw(&info.answer(nonce), from);
            }
        }
        let t = now_us();
        if t >= next_tick {
            let out = server.tick(t);
            send(&sock, out);
            if let Some(r) = &mut rec {
                let recs = r.rec.feed(server.states());
                if let Err(e) = r.write(recs) {
                    log(format!("recording stopped: {e}"));
                    rec = None;
                }
            }
            next_tick += TICK_US;
            if next_tick < t {
                next_tick = t + TICK_US; // fell behind (suspend): don't burst
            }
        }
        for l in server.log.drain(..) {
            log(match l {
                LogLine::Joined { id, name, addr } => format!("join  #{id} {name:?} from {addr}"),
                LogLine::Left { id, name, why } => format!("leave #{id} {name:?} ({why})"),
                LogLine::Refused { addr, reason, text } => format!("refused {addr}: {reason:?}: {text}"),
                LogLine::Chat { id, text } => format!("chat  #{id}: {text}"),
                LogLine::AmbientSource { id, source } if id == source => format!("world #{id} hosts its own area"),
                LogLine::AmbientSource { id, source: 0 } => format!("world #{id} has no host in reach"),
                LogLine::AmbientSource { id, source } => format!("world #{id} follows #{source}"),
                LogLine::Plugin(line) => format!("plugin {line}"),
            });
        }
        if t >= next_status {
            next_status = t + 60_000_000;
            log(format!(
                "status: {} players {:?}, {} bad datagrams, {} unrelayed events",
                server.player_count(),
                server.player_names(),
                sock.rejected,
                server.dropped_events
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if let Some(h) = http_server.as_mut() {
        h.stop();
    }
    send(&sock, server.shutdown());
    log("stopped".into());
    ExitCode::SUCCESS
}

/// B107: `--record DIR` / `record = "DIR"`: the recorder plus its open files.
struct Recording {
    dir: std::path::PathBuf,
    rec: Recorder,
    files: std::collections::HashMap<String, std::fs::File>,
}

impl Recording {
    fn start(dir: &str, now_us: u64) -> Result<Option<Self>, String> {
        if dir.is_empty() {
            return Ok(None);
        }
        // A folder per run, so a restart never overwrites an earlier recording.
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let dir = std::path::Path::new(dir).join(format!("session-{stamp}"));
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't create recording folder {}: {e}", dir.display()))?;
        Ok(Some(Self { dir, rec: Recorder::new(now_us, env!("CARGO_PKG_VERSION")), files: Default::default() }))
    }

    fn write(&mut self, recs: Vec<Rec>) -> std::io::Result<()> {
        use std::io::Write;
        for r in recs {
            match r {
                Rec::Open { file, header } => {
                    let mut f = std::fs::File::create(self.dir.join(&file))?;
                    f.write_all(header.as_bytes())?;
                    self.files.insert(file, f);
                }
                Rec::Line { file, line } => {
                    if let Some(f) = self.files.get_mut(&file) {
                        writeln!(f, "{line}")?;
                    }
                }
                Rec::Close { file } => {
                    self.files.remove(&file);
                }
            }
        }
        Ok(())
    }
}

/// A stdin line "quit" stops the server cleanly (Bye to everyone). Ctrl+C or killing the process
/// also works; players then time out after 10 s.
fn stdin_quit() -> std::io::Result<()> {
    std::thread::Builder::new().name("stdin".into()).spawn(|| {
        let mut line = String::new();
        while std::io::stdin().read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            if line.trim() == "quit" {
                STOP.store(true, Ordering::Relaxed);
                return;
            }
            line.clear();
        }
    })?;
    Ok(())
}
