//! The client's net thread (A71 overflow for B92): owns the UDP socket and Agent B's `ClientLink`,
//! and talks to the tick through two mailboxes (std channels used single-producer,
//! single-consumer). No game memory is touched here.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use revived_net::proto::{Event, Packet};
use revived_net::{ClientConfig, ClientLink, LinkEvent, Socket};

use super::session::{FromNet, ToNet};

/// The net thread's loop: until `stop` is set, the link closes or the tick side hangs up.
/// `epoch` is the clock both threads count µs from. `log` gets one line per event worth one.
/// With `parting`, a ready Bye is kept in `core::parting` while joined, for `DllMain` to send when
/// the process ends (B92 clean leave); only the DLL's one net thread sets it.
#[allow(clippy::too_many_arguments)]
pub fn run(
    server: SocketAddr,
    cfg: ClientConfig,
    epoch: Instant,
    to_tick: Sender<FromNet>,
    from_tick: Receiver<ToNet>,
    stop: Arc<AtomicBool>,
    parting: bool,
    log: impl Fn(String),
) {
    let now = || epoch.elapsed().as_micros() as u64;
    let bind = if server.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let mut sock = match Socket::bind(bind) {
        Ok(s) => s,
        Err(e) => {
            log(format!("net: can't open a UDP socket: {e}"));
            let _ = to_tick.send(FromNet::Closed);
            return;
        }
    };
    log(format!("net: connecting to {server} as {:?}", cfg.name));
    let mut link = ClientLink::new(cfg);
    let send = |sock: &Socket, p: &Packet| {
        if let Err(e) = sock.send(p, server) {
            log(format!("net: send failed: {e}"));
        }
    };
    let mut last_clock: Option<(i64, u64)> = None;
    let mut armed = false;
    let mut next_refresh = Instant::now();
    let leave = |sock: &Socket, link: &mut ClientLink, armed: bool| {
        if armed {
            super::parting::disarm();
        }
        send(sock, &link.bye());
    };
    loop {
        if stop.load(Ordering::Relaxed) {
            leave(&sock, &mut link, armed);
            log("net: left (shutting down)".into());
            return;
        }
        let mut events = Vec::new();
        let (out, ev) = link.poll(now());
        out.iter().for_each(|p| send(&sock, p));
        events.extend(ev);
        loop {
            match sock.recv() {
                Ok(Some((p, from))) if from == server => {
                    let (out, ev) = link.receive(p, now());
                    out.iter().for_each(|p| send(&sock, p));
                    events.extend(ev);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    log(format!("net: recv error: {e}"));
                    break;
                }
            }
        }
        let mut closed = false;
        for e in events {
            let m = match e {
                LinkEvent::Joined { player_id, players } => FromNet::Joined { player_id, players },
                LinkEvent::Refused { reason, text } => {
                    closed = true;
                    FromNet::Refused { reason, text }
                }
                LinkEvent::Snapshot { server_time_us, players } => FromNet::Snapshot(
                    players
                        .into_iter()
                        .map(|p| (p.id, server_time_us.saturating_sub(p.age_ms as u64 * 1000), p.state))
                        .collect(),
                ),
                LinkEvent::Event(ev) => FromNet::Event(ev),
                LinkEvent::Ambient { server_time_us, entities } => FromNet::Ambient { server_time_us, entities },
                LinkEvent::Voice { sender, seq, flags, channel, data } => {
                    if let Ok(mut q) = crate::game::VOICE_IN.lock() {
                        if q.len() >= 128 {
                            q.pop_front();
                        }
                        q.push_back((sender, seq, flags, channel, data));
                    }
                    continue;
                }
                LinkEvent::Closed => {
                    closed = true;
                    FromNet::Closed
                }
            };
            if to_tick.send(m).is_err() {
                if armed {
                    super::parting::disarm();
                }
                return; // the tick side is gone
            }
        }
        if let Some(b) = link.clock().best() {
            if last_clock != Some((b.offset_us, b.rtt_us)) {
                last_clock = Some((b.offset_us, b.rtt_us));
                let _ = to_tick.send(FromNet::Clock { offset_us: b.offset_us, rtt_us: b.rtt_us });
            }
        }
        if closed {
            if armed {
                super::parting::disarm();
            }
            return;
        }
        if parting && Instant::now() >= next_refresh {
            next_refresh = Instant::now() + Duration::from_millis(250);
            if let Some(bye) = link.parting_bye() {
                if armed {
                    super::parting::refresh(&bye);
                } else if let Ok(clone) = sock.try_clone_std() {
                    super::parting::arm(clone, server, &bye);
                    armed = true;
                }
            }
        }
        loop {
            match from_tick.try_recv() {
                Ok(ToNet::State(s)) => {
                    if let Some(p) = link.send_state(s, now()) {
                        send(&sock, &p);
                    }
                }
                Ok(ToNet::Chat(text)) => link.send_event(Event::Chat { id: 0, text }),
                Ok(ToNet::Outfit(items)) => link.send_event(Event::Outfit { id: 0, items }),
                Ok(ToNet::Shot { origin, dir, weapon }) => link.send_event(Event::Shot { id: 0, origin, dir, weapon }),
                Ok(ToNet::Hit { target, damage }) => link.send_event(Event::Hit { id: 0, target, damage }),
                Ok(ToNet::AmbientOffer(on)) => link.send_event(Event::AmbientOffer { on }),
                Ok(ToNet::AmbientOutfit { key, items }) => link.send_event(Event::AmbientOutfit { key, items }),
                Ok(ToNet::AmbientKill { key, how }) => link.send_event(Event::AmbientKill { key, how }),
                Ok(ToNet::WorldWeather { prev, next, blend }) => link.send_event(Event::WorldWeather { prev, next, blend }),
                Ok(ToNet::PluginRpc { plugin, channel, payload }) => link.send_event(Event::PluginRpc { plugin, channel, payload }),
                Ok(ToNet::AmbientCombat { key, weapon, target, flags, shots }) => link.send_event(Event::AmbientCombat { key, weapon, target, flags, shots }),
                Ok(ToNet::Wanted(level)) => link.send_event(Event::Wanted { id: 0, level }),
                Ok(ToNet::WorldObject { model, pos, state }) => link.send_event(Event::WorldObject { id: 0, model, pos, state }),
                Ok(ToNet::VehicleLook { key, items }) => link.send_event(Event::VehicleLook { id: 0, key, items }),
                Ok(ToNet::VehicleStatus { key, bits }) => link.send_event(Event::VehicleStatus { id: 0, key, doors_open: bits[0], doors_broken: bits[1], tyres: bits[2], windows: bits[3], body: bits[4], engine: bits[5] }),
                Ok(ToNet::Ambient(entities)) => {
                    for p in link.send_ambient(&entities, now()) {
                        send(&sock, &p);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    leave(&sock, &mut link, armed);
                    return;
                }
            }
        }
        // MyVived (Phase 4): drain outgoing voice frames straight from the audio thread.
        if let Ok(mut q) = crate::game::VOICE_OUT.try_lock() {
            while let Some((seq, flags, channel, data)) = q.pop_front() {
                if let Some(p) = link.send_voice(seq, flags, channel, data) {
                    send(&sock, &p);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mock::MockGame;
    use crate::core::session::{Phase, Session};
    use revived_net::proto::PlayerState;
    use std::sync::mpsc::channel;

    /// The client (mock game + session + net thread) against Agent B's real server and a bot-like
    /// second client, all on loopback: the bot shows up as a projected ghost, and the server sees
    /// our state.
    #[test]
    fn mock_game_sees_a_second_player_through_the_real_server() {
        let mut srv_sock = Socket::bind("127.0.0.1:0").unwrap();
        let addr = srv_sock.local_addr().unwrap();
        let mut server = revived_server::Server::new(revived_server::Config::default(), [0, 0, 1]);
        let stop = Arc::new(AtomicBool::new(false));
        let srv_stop = stop.clone();
        let srv = std::thread::spawn(move || {
            let start = Instant::now();
            let mut next_tick = 0;
            let mut max_seen = 0;
            while !srv_stop.load(Ordering::Relaxed) {
                let t = start.elapsed().as_micros() as u64;
                while let Ok(Some((p, from))) = srv_sock.recv() {
                    for (q, to) in server.handle(p, from, t) {
                        let _ = srv_sock.send(&q, to);
                    }
                }
                if t >= next_tick {
                    next_tick = t + revived_server::TICK_US;
                    for (q, to) in server.tick(t) {
                        let _ = srv_sock.send(&q, to);
                    }
                }
                max_seen = max_seen.max(server.player_count());
                std::thread::sleep(Duration::from_millis(1));
            }
            max_seen
        });
        let epoch = Instant::now();
        let cfg = |name: &str| ClientConfig { name: name.into(), password: String::new(), version: [0, 0, 1], exe_sha256: [0; 32] };
        // The "bot": a second net thread whose tick side sends a fixed state 10 m ahead of the mock player.
        let (bot_in_tx, _bot_in_rx) = channel();
        let (bot_out_tx, bot_out_rx) = channel();
        let bstop = stop.clone();
        let bot = std::thread::spawn(move || run(addr, cfg("bot"), epoch, bot_in_tx, bot_out_rx, bstop, false, |_| {}));
        // Our client.
        let (in_tx, in_rx) = channel();
        let (out_tx, out_rx) = channel();
        let nstop = stop.clone();
        let net = std::thread::spawn(move || run(addr, cfg("me"), epoch, in_tx, out_rx, nstop, false, |_| {}));
        let mut s = Session::new();
        let mut g = MockGame::new();
        let mut seen = false;
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(10));
            let _ = bot_out_tx.send(ToNet::State(PlayerState { pos: [0.0, 10.0, 0.0], ..Default::default() }));
            while let Ok(m) = in_rx.try_recv() {
                s.on_net(m);
            }
            for m in s.tick(&mut g, epoch.elapsed().as_micros() as u64) {
                out_tx.send(m).unwrap();
            }
            if s.views.iter().any(|v| v.name == "bot" && v.screen.is_some_and(|p| (p[0] - 0.5).abs() < 0.01)) {
                seen = true;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        net.join().unwrap();
        bot.join().unwrap();
        let max_players = srv.join().unwrap();
        assert_eq!(s.phase, Phase::Joined);
        assert!(seen, "no ghost: {}", s.summary());
        assert_eq!(max_players, 2);
        assert!(s.states_sent > 0 && s.rtt_us.is_some());
    }

    /// B92 clean leave, end to end on loopback: our net thread (parting on) joins the real server;
    /// then, as if the process ended, only `parting::send` speaks for us. The other player gets
    /// Leave right away instead of after the server's 10 s timeout.
    #[test]
    fn the_parting_bye_from_detach_makes_the_server_send_leave() {
        let _l = crate::core::parting::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::core::parting::disarm();
        let mut srv_sock = Socket::bind("127.0.0.1:0").unwrap();
        let addr = srv_sock.local_addr().unwrap();
        let mut server = revived_server::Server::new(revived_server::Config::default(), [0, 0, 1]);
        let stop = Arc::new(AtomicBool::new(false));
        let srv_stop = stop.clone();
        let srv = std::thread::spawn(move || {
            let start = Instant::now();
            let mut next_tick = 0;
            let mut left = Vec::new();
            while !srv_stop.load(Ordering::Relaxed) {
                let t = start.elapsed().as_micros() as u64;
                while let Ok(Some((p, from))) = srv_sock.recv() {
                    for (q, to) in server.handle(p, from, t) {
                        let _ = srv_sock.send(&q, to);
                    }
                }
                if t >= next_tick {
                    next_tick = t + revived_server::TICK_US;
                    for (q, to) in server.tick(t) {
                        let _ = srv_sock.send(&q, to);
                    }
                }
                for l in server.log.drain(..) {
                    if let revived_server::LogLine::Left { name, why, .. } = l {
                        left.push(format!("{name} {why}"));
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            left
        });
        let epoch = Instant::now();
        let cfg = |name: &str| ClientConfig { name: name.into(), password: String::new(), version: [0, 0, 1], exe_sha256: [0; 32] };
        let (other_tx, other_rx) = channel();
        let (_other_out, other_out_rx) = channel::<ToNet>();
        let ostop = stop.clone();
        let other = std::thread::spawn(move || run(addr, cfg("other"), epoch, other_tx, other_out_rx, ostop, false, |_| {}));
        let (me_tx, _me_rx) = channel();
        let (me_out, me_out_rx) = channel::<ToNet>();
        let mstop = stop.clone();
        let me = std::thread::spawn(move || run(addr, cfg("me"), epoch, me_tx, me_out_rx, mstop, true, |_| {}));
        let wait = Instant::now();
        while !crate::core::parting::is_armed() && wait.elapsed() < Duration::from_secs(3) {
            let _ = me_out.send(ToNet::State(PlayerState::default()));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(crate::core::parting::is_armed(), "the net thread never armed a parting Bye");
        // Some traffic after it was armed, so the ready Bye isn't the very next packet.
        for _ in 0..10 {
            let _ = me_out.send(ToNet::State(PlayerState::default()));
            std::thread::sleep(Duration::from_millis(20));
        }
        let sent_at = Instant::now();
        assert!(crate::core::parting::send());
        let mut leave_after = None;
        while sent_at.elapsed() < Duration::from_secs(3) {
            if let Ok(FromNet::Event(Event::Leave { .. })) = other_rx.recv_timeout(Duration::from_millis(50)) {
                leave_after = Some(sent_at.elapsed());
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        me.join().unwrap();
        other.join().unwrap();
        let left = srv.join().unwrap();
        let after = leave_after.expect("no Leave within 3 s of the parting Bye");
        assert!(after < Duration::from_secs(1), "Leave took {after:?}");
        assert_eq!(left.first().map(String::as_str), Some("me bye"), "server log: {left:?}");
        assert!(!crate::core::parting::is_armed(), "stopping disarms");
    }
}
