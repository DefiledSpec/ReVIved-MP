//! Integration tests for Phase 4 proximity & radio voice routing and server Lua voice controls.

use std::net::SocketAddr;

use revived_net::proto::{voice_flags, Event, Packet, PlayerState};
use revived_net::{ClientConfig, ClientLink, LinkEvent};
use revived_server::{Config, Server, TICK_US};

const V: [u16; 3] = [0, 0, 91];

fn addr(n: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 43000 + n))
}

struct Client {
    link: ClientLink,
    addr: SocketAddr,
    pos: [f64; 3],
    voice_in: Vec<(u8, u16, u8, u16)>,
}

struct World {
    server: Server,
    clients: Vec<Client>,
    now: u64,
}

impl World {
    fn new(cfg: Config) -> Self {
        Self { server: Server::new(cfg, V), clients: Vec::new(), now: 1_000_000 }
    }

    fn add(&mut self, name: &str, pos: [f64; 3]) -> usize {
        let i = self.clients.len();
        self.clients.push(Client {
            link: ClientLink::new(ClientConfig { name: name.into(), password: String::new(), version: V, exe_sha256: [0; 32] }),
            addr: addr(i as u16),
            pos,
            voice_in: Vec::new(),
        });
        i
    }

    fn send_to_server(&mut self, ci: usize, pkt: Packet) {
        let from = self.clients[ci].addr;
        let pkt = Packet::decode(&pkt.encode().unwrap()).unwrap();
        for (q, to) in self.server.handle(pkt, from, self.now) {
            let ti = self.clients.iter().position(|c| c.addr == to).unwrap();
            let q = Packet::decode(&q.encode().unwrap()).unwrap();
            let (reply, evs) = self.clients[ti].link.receive(q, self.now);
            for ev in evs {
                if let LinkEvent::Voice { sender, seq, flags, channel, .. } = ev {
                    self.clients[ti].voice_in.push((sender, seq, flags, channel));
                }
            }
            for r in reply {
                self.send_to_server(ti, r);
            }
        }
    }

    fn step(&mut self) {
        self.now += TICK_US;
        for ci in 0..self.clients.len() {
            let (out, _) = self.clients[ci].link.poll(self.now);
            for p in out {
                self.send_to_server(ci, p);
            }
            let st = PlayerState { pos: self.clients[ci].pos, ..Default::default() };
            if let Some(p) = self.clients[ci].link.send_state(st, self.now) {
                self.send_to_server(ci, p);
            }
        }
        for (q, to) in self.server.tick(self.now) {
            let ti = self.clients.iter().position(|c| c.addr == to).unwrap();
            let q = Packet::decode(&q.encode().unwrap()).unwrap();
            let (reply, evs) = self.clients[ti].link.receive(q, self.now);
            for ev in evs {
                if let LinkEvent::Voice { sender, seq, flags, channel, .. } = ev {
                    self.clients[ti].voice_in.push((sender, seq, flags, channel));
                }
            }
            for r in reply {
                self.send_to_server(ti, r);
            }
        }
    }

    fn run(&mut self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }
}

#[test]
fn proximity_radio_range_and_mute_work_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin = tmp.path().join("voice-ctrl");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("server.lua"),
        r#"
revived.command("shout", function(p) p:setVoiceRange(150) end)
revived.command("radio", function(p, args) p:setRadioChannel(tonumber(args[1]) or 0) end)
revived.command("mute", function(p) p:setVoiceMuted(true) end)
"#,
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.plugins_dir = tmp.path().display().to_string();
    cfg.voice = true;
    cfg.voice_range_m = 25.0;

    let mut w = World::new(cfg);
    let alice = w.add("Alice", [0.0, 0.0, 0.0]);
    let near = w.add("Near", [10.0, 0.0, 0.0]);
    let far = w.add("Far", [100.0, 0.0, 0.0]);
    w.run(15);

    // 1. Default 25 m proximity: Near hears Alice, Far does NOT.
    let pkt = w.clients[alice].link.send_voice(1, voice_flags::PROXIMITY, 0, vec![0xAA; 164]).unwrap();
    w.send_to_server(alice, pkt);
    assert_eq!(w.clients[near].voice_in, vec![(1, 1, voice_flags::PROXIMITY, 0)]);
    assert!(w.clients[far].voice_in.is_empty());

    // 2. Alice uses `/shout` -> range becomes 150 m -> Far now hears Alice!
    w.clients[alice].link.send_event(Event::Chat { id: 0, text: "/shout".into() });
    w.run(5);
    let pkt = w.clients[alice].link.send_voice(2, voice_flags::PROXIMITY, 0, vec![0xBB; 164]).unwrap();
    w.send_to_server(alice, pkt);
    assert_eq!(w.clients[far].voice_in, vec![(1, 2, voice_flags::PROXIMITY, 0)]);

    // 3. Alice & Far join radio channel 911; Far moves 500 m away -> radio voice still reaches Far, NOT Near!
    w.clients[far].pos = [500.0, 0.0, 0.0];
    w.clients[alice].link.send_event(Event::Chat { id: 0, text: "/radio 911".into() });
    w.clients[far].link.send_event(Event::Chat { id: 0, text: "/radio 911".into() });
    w.run(5);
    w.clients[near].voice_in.clear();
    w.clients[far].voice_in.clear();

    let pkt = w.clients[alice].link.send_voice(3, voice_flags::RADIO, 911, vec![0xCC; 164]).unwrap();
    w.send_to_server(alice, pkt);
    assert_eq!(w.clients[far].voice_in, vec![(1, 3, voice_flags::RADIO, 911)]);
    assert!(w.clients[near].voice_in.is_empty());

    // 4. Mute blocks all voice from Alice.
    w.clients[alice].link.send_event(Event::Chat { id: 0, text: "/mute".into() });
    w.run(5);
    w.clients[far].voice_in.clear();
    let pkt = w.clients[alice].link.send_voice(4, voice_flags::PROXIMITY | voice_flags::RADIO, 911, vec![0xDD; 164]).unwrap();
    w.send_to_server(alice, pkt);
    assert!(w.clients[far].voice_in.is_empty());
}
