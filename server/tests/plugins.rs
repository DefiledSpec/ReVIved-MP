//! End-to-end integration tests for the MyVived Phase 1 server Luau plugin host:
//! plugin manifests, `config.json`, exports/calls, commands, permissions, chat cancellation,
//! replicated StateBags, client↔server PluginRpc, built-in ClientActions, timers and ResourceManifest.

use std::net::SocketAddr;

use revived_net::proto::{client_action, state_scope, Event, Packet, PlayerState};
use revived_net::{ClientConfig, ClientLink, LinkEvent};
use revived_server::{Config, Server, TICK_US};

const V: [u16; 3] = [0, 0, 91];

fn addr(n: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 42000 + n))
}

fn client_cfg(name: &str) -> ClientConfig {
    ClientConfig { name: name.into(), password: String::new(), version: V, exe_sha256: [7; 32] }
}

struct Client {
    link: ClientLink,
    addr: SocketAddr,
    events: Vec<LinkEvent>,
}

struct World {
    server: Server,
    clients: Vec<Client>,
    now: u64,
    wire: Vec<(Option<usize>, SocketAddr, Packet)>,
}

impl World {
    fn new(c: Config) -> Self {
        Self { server: Server::new(c, V), clients: Vec::new(), now: 1_000_000, wire: Vec::new() }
    }

    fn add(&mut self, name: &str) -> usize {
        let n = self.clients.len();
        self.clients.push(Client { link: ClientLink::new(client_cfg(name)), addr: addr(n as u16), events: Vec::new() });
        n
    }

    fn put(&mut self, to: Option<usize>, from: SocketAddr, p: Packet) {
        let p = Packet::decode(&p.encode().unwrap()).unwrap();
        self.wire.push((to, from, p));
    }

    fn deliver(&mut self) {
        while !self.wire.is_empty() {
            let batch = std::mem::take(&mut self.wire);
            for (to, from, p) in batch {
                match to {
                    None => {
                        for (q, a) in self.server.handle(p, from, self.now) {
                            let ci = self.clients.iter().position(|c| c.addr == a).unwrap();
                            self.put(Some(ci), addr(999), q);
                        }
                    }
                    Some(ci) => {
                        let (out, evs) = self.clients[ci].link.receive(p, self.now);
                        self.clients[ci].events.extend(evs);
                        let a = self.clients[ci].addr;
                        for q in out {
                            self.put(None, a, q);
                        }
                    }
                }
            }
        }
    }

    fn step(&mut self) {
        self.now += TICK_US;
        for ci in 0..self.clients.len() {
            let (out, ev) = self.clients[ci].link.poll(self.now);
            self.clients[ci].events.extend(ev);
            let a = self.clients[ci].addr;
            for q in out {
                self.put(None, a, q);
            }
            if let Some(q) = self.clients[ci].link.send_state(PlayerState::default(), self.now) {
                self.put(None, a, q);
            }
        }
        self.deliver();
        let out = self.server.tick(self.now);
        for (q, a) in out {
            let ci = self.clients.iter().position(|c| c.addr == a).unwrap();
            self.put(Some(ci), addr(999), q);
        }
        self.deliver();
    }

    fn run(&mut self, steps: usize) {
        for _ in 0..steps {
            self.step();
        }
    }

    fn events_of(&self, ci: usize) -> Vec<Event> {
        self.clients[ci]
            .events
            .iter()
            .filter_map(|e| match e {
                LinkEvent::Event(ev) => Some(ev.clone()),
                _ => None,
            })
            .collect()
    }
}

#[test]
fn two_plugins_communicate_with_exports_commands_state_bags_and_rpcs() {
    let tmp = tempfile::tempdir().unwrap();

    // Plugin 1: wallets (bare folder with server.lua + config.json)
    let wallets = tmp.path().join("wallets");
    std::fs::create_dir_all(&wallets).unwrap();
    std::fs::write(wallets.join("config.json"), r#"{"start": 100, "currency": "USD"}"#).unwrap();
    std::fs::write(
        wallets.join("server.lua"),
        r#"
revived.state:set("currency", config.currency)

local balances = {}

revived.on("playerJoin", function(p)
    balances[p.id] = config.start
    p.state:set("cash", config.start)
    p:notify("Welcome " .. p.name .. "!")
end)

revived.export("getCash", function(pid)
    return balances[pid] or 0
end)

revived.export("addCash", function(pid, delta)
    local next_bal = (balances[pid] or 0) + delta
    balances[pid] = next_bal
    local p = revived.player(pid)
    if p then
        p.state:set("cash", next_bal)
    end
    return next_bal
end)

revived.command("pay", function(sender, args)
    local target = revived.player(args[1])
    local amount = tonumber(args[2]) or 0
    if not target or amount <= 0 or (balances[sender.id] or 0) < amount then
        sender:chat("invalid payment")
        return
    end
    revived.call("wallets", "addCash", sender.id, -amount)
    revived.call("wallets", "addCash", target.id, amount)
    sender:chat("paid " .. target.name .. " " .. tostring(amount))
end)
"#,
    )
    .unwrap();

    // Plugin 2: shop (full plugin.toml + client/main.lua + ui/index.html)
    let shop = tmp.path().join("shop");
    std::fs::create_dir_all(shop.join("client")).unwrap();
    std::fs::create_dir_all(shop.join("ui")).unwrap();
    std::fs::write(
        shop.join("plugin.toml"),
        r#"
name = "shop"
version = "0.2.0"
server_scripts = ["server.lua"]
client_scripts = ["client/main.lua"]
ui_page = "ui/index.html"
ui_files = ["ui/**"]
[capabilities]
ui = true
"#,
    )
    .unwrap();
    std::fs::write(shop.join("client/main.lua"), "-- client shop script").unwrap();
    std::fs::write(shop.join("ui/index.html"), "<html>Shop</html>").unwrap();
    std::fs::write(
        shop.join("server.lua"),
        r#"
revived.onClient("buy", function(p, data)
    local cash = revived.call("wallets", "getCash", p.id)
    if cash < 40 then
        p:emit("receipt", { ok = false, reason = "broke" })
        return
    end
    local left = revived.call("wallets", "addCash", p.id, -40)
    p:heal()
    p:emit("receipt", { ok = true, item = data.id, balance = left })
end)
"#,
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.plugins_dir = tmp.path().display().to_string();
    cfg.http_port = 7778;

    let mut w = World::new(cfg);
    assert_eq!(w.server.plugins.loaded_plugins, vec!["shop", "wallets"]);

    let alice = w.add("Alice");
    w.run(15);
    let bob = w.add("Bob");
    w.run(15);

    // Bob should have received ResourceManifest, global currency StateBag, and Alice's cash StateBag.
    let bob_evs = w.events_of(bob);
    assert!(bob_evs.iter().any(|e| matches!(
        e,
        Event::ResourceManifest { http_port: 7778, token, hash }
            if *token == w.server.resource_token() && *hash == w.server.resource_registry().manifest_hash
    )));
    assert!(bob_evs.iter().any(|e| matches!(
        e,
        Event::StateBag { scope: state_scope::GLOBAL, target: 0, key, value }
            if key == "currency" && value == br#""USD""#
    )));
    assert!(bob_evs.iter().any(|e| matches!(
        e,
        Event::StateBag { scope: state_scope::PLAYER, target: 1, key, value }
            if key == "cash" && value == b"100"
    )));

    // Alice got her welcome ClientAction::NOTIFY.
    assert!(w.events_of(alice).iter().any(|e| matches!(
        e,
        Event::ClientAction { action: client_action::NOTIFY, payload } if payload == b"Welcome Alice!"
    )));

    // Alice runs `/pay Bob 30`.
    w.clients[alice].link.send_event(Event::Chat { id: 0, text: "/pay Bob 30".into() });
    w.run(10);

    // `/pay` must NOT leak into Bob's public chat.
    assert!(!w.events_of(bob).iter().any(|e| matches!(e, Event::Chat { text, .. } if text == "/pay Bob 30")));
    // Alice receives updated cash StateBag (70) and confirmation chat.
    assert!(w.events_of(alice).iter().any(|e| matches!(
        e,
        Event::StateBag { scope: state_scope::PLAYER, target: 1, key, value } if key == "cash" && value == b"70"
    )));
    assert!(w.events_of(bob).iter().any(|e| matches!(
        e,
        Event::StateBag { scope: state_scope::PLAYER, target: 2, key, value } if key == "cash" && value == b"130"
    )));

    // Alice sends a client->server PluginRpc to buy a medkit from `shop`.
    w.clients[alice].link.send_event(Event::PluginRpc {
        plugin: "shop".into(),
        channel: "buy".into(),
        payload: br#"{"id":"medkit"}"#.to_vec(),
    });
    w.run(10);

    let alice_evs = w.events_of(alice);
    assert!(alice_evs.iter().any(|e| matches!(e, Event::ClientAction { action: client_action::HEAL, .. })));
    let receipt = alice_evs.iter().find_map(|e| match e {
        Event::PluginRpc { plugin, channel, payload } if plugin == "shop" && channel == "receipt" => {
            Some(serde_json::from_slice::<serde_json::Value>(payload).unwrap())
        }
        _ => None,
    });
    let receipt = receipt.expect("shop receipt RPC");
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["item"], "medkit");
    assert_eq!(receipt["balance"], 30);
}

#[test]
fn chat_cancellation_permissions_timers_and_leave_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("modtools");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(
        p.join("server.lua"),
        r#"
revived.on("chat", function(player, msg)
    if string.find(msg, "badword") then
        player:chat("message blocked")
        return false
    end
end)

revived.command("secret", { perm = "players.kick" }, function(player, args)
    player:teleport(10, 20, 30)
end)

revived.on("playerJoin", function(player)
    player.state:set("online", true)
    revived.setTimeout(150, function()
        revived.broadcast("ping", { who = player.name })
    end)
end)

revived.on("playerLeave", function(player, why)
    revived.broadcastChat(player.name .. " left: " .. why)
end)
"#,
    )
    .unwrap();

    let mut cfg = Config::parse("admins = \"AdminUser\"\n").unwrap();
    cfg.plugins_dir = tmp.path().display().to_string();

    let mut w = World::new(cfg);
    let admin = w.add("AdminUser");
    let guest = w.add("RegularGuy");
    w.run(15);

    // 1. Timer fired after 150 ms (3 ticks * 50 ms) and broadcast `ping` RPC.
    assert!(w.events_of(admin).iter().any(|e| matches!(
        e,
        Event::PluginRpc { plugin, channel, .. } if plugin == "modtools" && channel == "ping"
    )));

    // 2. Chat filter cancels "badword" for other players.
    w.clients[guest].link.send_event(Event::Chat { id: 0, text: "say badword here".into() });
    w.run(10);
    assert!(!w.events_of(admin).iter().any(|e| matches!(e, Event::Chat { text, .. } if text.contains("badword"))));
    assert!(w.events_of(guest).iter().any(|e| matches!(e, Event::Chat { id: 0, text } if text == "message blocked")));

    // 3. Permission-gated command: denied for RegularGuy, allowed for AdminUser.
    w.clients[guest].link.send_event(Event::Chat { id: 0, text: "/secret".into() });
    w.clients[admin].link.send_event(Event::Chat { id: 0, text: "/secret".into() });
    w.run(10);
    assert!(!w.events_of(guest).iter().any(|e| matches!(e, Event::ClientAction { action: client_action::TELEPORT, .. })));
    assert!(w.events_of(guest).iter().any(|e| matches!(e, Event::Chat { id: 0, text } if text.contains("permission"))));
    assert!(w.events_of(admin).iter().any(|e| matches!(e, Event::ClientAction { action: client_action::TELEPORT, .. })));

    // 4. Clean Bye fires `playerLeave` and deletes RegularGuy's player-scoped StateBag.
    let bye = w.clients[guest].link.bye();
    let ga = w.clients[guest].addr;
    w.put(None, ga, bye);
    w.run(10);
    assert!(w.events_of(admin).iter().any(|e| matches!(
        e,
        Event::Chat { id: 0, text } if text.contains("RegularGuy left:")
    )));
    assert!(w.events_of(admin).iter().any(|e| matches!(
        e,
        Event::StateBag { scope: state_scope::PLAYER, target: 2, key, value } if key == "online" && value.is_empty()
    )));
}
