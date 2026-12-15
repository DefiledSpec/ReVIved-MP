//! Full-stack integration test driving the shipped `examples/plugins/demo-shop/` plugin through:
//! `ResourceRegistry` -> `ResourceHttpServer` -> `sync_from_server` -> `ClientPluginHost` +
//! `NuiAssetRouter` + `revived_server::Server` over real encoded `Packet`s!

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use revived::plugins::{ClientEffect, ClientPluginHost, ClientWorldSnap, UiCommand};
use revived::ui::router::{build_dispatch_js, parse_ipc_envelope, NuiAssetRouter};
use revived_net::proto::{client_action, state_scope, Event, Packet, PlayerState};
use revived_net::{ClientConfig, ClientLink, LinkEvent};
use revived_resources::http::{sync_from_server, ResourceHttpServer};
use revived_resources::ClientCache;
use revived_script::VmConfig;
use revived_server::{Config, Server, TICK_US};

const V: [u16; 3] = [0, 0, 91];

#[test]
fn demo_shop_example_plugin_works_end_to_end() {
    let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples")
        .join("plugins");

    let mut srv_cfg = Config::default();
    srv_cfg.plugins_dir = examples_dir.display().to_string();
    srv_cfg.http_port = 7778;

    let mut server = Server::new(srv_cfg, V);
    assert!(server.plugins.loaded_plugins.contains(&"demo-shop".to_string()));
    assert!(server.resource_registry().has_client_assets());

    // Start real HTTP asset server for the example plugin
    let mut http_srv = ResourceHttpServer::start(
        "127.0.0.1:0",
        Arc::new(server.resource_registry().clone()),
        server.resource_token(),
    )
    .unwrap();

    // Connect a simulated client over real Packet encode/decode
    let c_addr: SocketAddr = "127.0.0.1:45001".parse().unwrap();
    let mut link = ClientLink::new(ClientConfig {
        name: "Jesse".into(),
        password: String::new(),
        version: V,
        exe_sha256: [0; 32],
    });
    let mut now = 1_000_000u64;
    let mut all_events = Vec::new();

    let step = |server: &mut Server, link: &mut ClientLink, now: &mut u64, all_events: &mut Vec<Event>| {
        *now += TICK_US;
        let (out, evs) = link.poll(*now);
        for e in evs {
            if let LinkEvent::Event(ev) = e {
                all_events.push(ev);
            }
        }
        let mut to_server = out;
        if let Some(p) = link.send_state(PlayerState::default(), *now) {
            to_server.push(p);
        }
        for p in to_server {
            let p = Packet::decode(&p.encode().unwrap()).unwrap();
            for (q, _) in server.handle(p, c_addr, *now) {
                let q = Packet::decode(&q.encode().unwrap()).unwrap();
                let (_, evs) = link.receive(q, *now);
                for e in evs {
                    if let LinkEvent::Event(ev) = e {
                        all_events.push(ev);
                    }
                }
            }
        }
        for (q, _) in server.tick(*now) {
            let q = Packet::decode(&q.encode().unwrap()).unwrap();
            let (_, evs) = link.receive(q, *now);
            for e in evs {
                if let LinkEvent::Event(ev) = e {
                    all_events.push(ev);
                }
            }
        }
    };

    for _ in 0..15 {
        step(&mut server, &mut link, &mut now, &mut all_events);
    }

    // 1. Client received ResourceManifest -> downloads verified bundle over HTTP
    let manifest_ev = all_events.iter().find_map(|e| match e {
        Event::ResourceManifest { token, hash, .. } => Some((*token, *hash)),
        _ => None,
    });
    let (token, hash) = manifest_ev.expect("ResourceManifest event");

    let tmp_cache = tempfile::tempdir().unwrap();
    let cache = ClientCache::open(tmp_cache.path().to_path_buf()).unwrap();
    let bundle = sync_from_server(http_srv.local_addr(), token, hash, &cache).unwrap();
    http_srv.stop();

    // 2. Verify NUI asset router serves all 3 UI files cleanly
    let router = NuiAssetRouter::new(Some(bundle.clone()));
    assert_eq!(router.resolve(&NuiAssetRouter::page_url("demo-shop", "ui/index.html")).status, 200);
    assert_eq!(router.resolve("http://nui.localhost/demo-shop/ui/style.css").status, 200);
    assert_eq!(router.resolve("http://nui.localhost/demo-shop/ui/app.js").status, 200);

    // 3. Load client script into ClientPluginHost + feed received StateBags
    let mut client_host = ClientPluginHost::new();
    client_host.load_bundle(&bundle, VmConfig::client());
    assert_eq!(client_host.loaded_plugins, vec!["demo-shop"]);
    client_host.sync_world(ClientWorldSnap { now_us: now, local_id: 1, local_pos: Some([0.0; 3]), peers: vec![] });
    for ev in &all_events {
        if let Event::StateBag { scope, target, key, value } = ev {
            client_host.apply_state_bag(*scope, *target, key.clone(), value.clone());
        }
    }
    assert_eq!(client_host.state_raw(state_scope::PLAYER, 1, "cash").as_deref(), Some(b"500".as_slice()));
    let _ = client_host.drain_effects();

    // 4. Press 'E' -> opens UI, captures focus, freezes ped, emits `open` RPC to server
    client_host.dispatch_key_press(0x45);
    let open_effects = client_host.drain_effects();
    assert!(open_effects.iter().any(|e| matches!(e, ClientEffect::Ui(UiCommand::Show { plugin, visible: true }) if plugin == "demo-shop")));
    assert!(open_effects.iter().any(|e| matches!(e, ClientEffect::Ui(UiCommand::SetFocus { keyboard: true, cursor: true, .. }))));
    for eff in open_effects {
        if let ClientEffect::EmitRpc { plugin, channel, payload } = eff {
            link.send_event(Event::PluginRpc { plugin, channel, payload });
        }
    }

    // 5. Server replies with `catalog` RPC -> client script forwards to WebView2 JS
    let before = all_events.len();
    for _ in 0..8 {
        step(&mut server, &mut link, &mut now, &mut all_events);
    }
    for ev in &all_events[before..] {
        if let Event::PluginRpc { plugin, channel, payload } = ev {
            client_host.on_server_rpc(plugin, channel, payload);
        }
    }
    let catalog_js = client_host.drain_effects().into_iter().find_map(|e| match e {
        ClientEffect::Ui(UiCommand::Send { plugin, json }) if plugin == "demo-shop" => build_dispatch_js(&json),
        _ => None,
    });
    let catalog_js = catalog_js.expect("catalog UI send");
    assert!(catalog_js.contains("First-Aid Kit"));

    // 6. Simulate clicking "First-Aid Kit" in WebView2 (`window.revived.post("buy", {id:"medkit"})`)
    let (ch, data) = parse_ipc_envelope(r#"{"channel":"buy","data":{"id":"medkit"}}"#).unwrap();
    client_host.on_ui_message("demo-shop", &ch, &data);
    for eff in client_host.drain_effects() {
        if let ClientEffect::EmitRpc { plugin, channel, payload } = eff {
            link.send_event(Event::PluginRpc { plugin, channel, payload });
        }
    }

    let before_buy = all_events.len();
    for _ in 0..8 {
        step(&mut server, &mut link, &mut now, &mut all_events);
    }
    let buy_evs = &all_events[before_buy..];
    // Server deducted $75 (500 -> 425), sent ClientAction::HEAL, and emitted `receipt` RPC!
    assert!(buy_evs.iter().any(|e| matches!(e, Event::ClientAction { action: client_action::HEAL, .. })));
    assert!(buy_evs.iter().any(|e| matches!(
        e,
        Event::StateBag { scope: state_scope::PLAYER, target: 1, key, value } if key == "cash" && value == b"425"
    )));
    assert!(buy_evs.iter().any(|e| matches!(
        e,
        Event::PluginRpc { plugin, channel, .. } if plugin == "demo-shop" && channel == "receipt"
    )));
}
