//! `ClientLink`: the client side of a session (Hello → Challenge → Welcome, then State, Ping and
//! events). No I/O and no clock: the caller passes times in µs and sends the packets it returns.
//! Shared by revived-bot and the client DLL's net thread.

use revived_proto::{password_hash, AmbientEntity, Event, Header, Message, Packet, PlayerState, RefuseReason, SnapshotEntry, MAX_AMBIENT_PER_MSG};

use crate::{ClockSync, Connection};

/// Hello is resent this often until the server answers.
pub const HELLO_RESEND_US: u64 = 500_000;
/// A Ping goes out this often once joined (docs/protocol.md kind 7).
pub const PING_EVERY_US: u64 = 1_000_000;
/// Give up on a server silent this long (joining or joined).
pub const SERVER_TIMEOUT_US: u64 = 10_000_000;

#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub name: String,
    /// Empty when the server has no password.
    pub password: String,
    /// ReVIved version, `[0, milestone, n]`.
    pub version: [u16; 3],
    /// SHA-256 of the title exe (larp.exe), for the server's build check.
    pub exe_sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkState {
    Connecting,
    Joined { player_id: u8 },
    Refused { reason: RefuseReason, text: String },
    /// Server said Bye, or went silent for `SERVER_TIMEOUT_US`.
    Closed,
}

/// What the caller should act on after `receive` or `poll`.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkEvent {
    Joined { player_id: u8, players: Vec<(u8, String)> },
    Refused { reason: RefuseReason, text: String },
    /// Other players' states. The server splits one tick into batches of up to 7 players, so a
    /// snapshot can be passed on out of order: each entry is kept only if it is newer
    /// (`server_time_us`) than anything already passed on for that player (B97). Per player, times
    /// only go forward.
    Snapshot { server_time_us: u64, players: Vec<SnapshotEntry> },
    Event(Event),
    /// B99: the ambient host's vehicles and peds near us, one message of a relay (a relay can take
    /// several). Messages from an older relay than one already passed on are dropped.
    Ambient { server_time_us: u64, entities: Vec<AmbientEntity> },
    /// MyVived (Phase 4): an unreliable incoming voice frame from `sender`.
    Voice { sender: u8, seq: u16, flags: u8, channel: u16, data: Vec<u8> },
    Closed,
}

pub struct ClientLink {
    cfg: ClientConfig,
    state: LinkState,
    salt: Option<[u8; 16]>,
    conn: Connection,
    clock: ClockSync,
    last_hello_us: Option<u64>,
    last_ping_us: Option<u64>,
    last_heard_us: Option<u64>,
    started_us: Option<u64>,
    /// Per player id: `server_time_us` of the newest snapshot entry passed on (B97).
    peer_time: [Option<u64>; 256],
    /// `time_us` of the newest Ambient relay passed on (B99).
    ambient_time: Option<u64>,
}

impl ClientLink {
    pub fn new(cfg: ClientConfig) -> Self {
        Self {
            cfg,
            state: LinkState::Connecting,
            salt: None,
            conn: Connection::new(0),
            clock: ClockSync::new(),
            last_hello_us: None,
            last_ping_us: None,
            last_heard_us: None,
            started_us: None,
            peer_time: [None; 256],
            ambient_time: None,
        }
    }

    pub fn state(&self) -> &LinkState {
        &self.state
    }

    pub fn player_id(&self) -> Option<u8> {
        match self.state {
            LinkState::Joined { player_id } => Some(player_id),
            _ => None,
        }
    }

    pub fn clock(&self) -> &ClockSync {
        &self.clock
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    fn hello(&self) -> Packet {
        let password_hash = match &self.salt {
            Some(salt) => password_hash(&self.cfg.password, salt),
            None => [0; 32],
        };
        raw(Message::Hello {
            name: self.cfg.name.clone(),
            password_hash,
            version: self.cfg.version,
            exe_sha256: self.cfg.exe_sha256,
        })
    }

    /// Timers: Hello resends while connecting, Ping while joined, and the silence timeout.
    /// Call every frame or tick; returns packets to send.
    pub fn poll(&mut self, now_us: u64) -> (Vec<Packet>, Option<LinkEvent>) {
        let started = *self.started_us.get_or_insert(now_us);
        let heard = self.last_heard_us.unwrap_or(started);
        let mut out = Vec::new();
        match self.state {
            LinkState::Connecting | LinkState::Joined { .. } if now_us.saturating_sub(heard) > SERVER_TIMEOUT_US => {
                self.state = LinkState::Closed;
                return (out, Some(LinkEvent::Closed));
            }
            LinkState::Connecting if self.last_hello_us.is_none_or(|t| now_us.saturating_sub(t) >= HELLO_RESEND_US) => {
                self.last_hello_us = Some(now_us);
                out.push(self.hello());
            }
            LinkState::Joined { .. } if self.last_ping_us.is_none_or(|t| now_us.saturating_sub(t) >= PING_EVERY_US) => {
                self.last_ping_us = Some(now_us);
                out.push(self.conn.build(Message::Ping { t0: now_us }));
            }
            _ => {}
        }
        (out, None)
    }

    /// The local player's state, to send at the tick rate. `None` until joined.
    pub fn send_state(&mut self, state: PlayerState, now_us: u64) -> Option<Packet> {
        self.player_id()?;
        Some(self.conn.build(Message::State { client_time_us: now_us, state }))
    }

    /// MyVived (Phase 4): sends one unreliable encoded voice frame. `None` until joined.
    pub fn send_voice(&mut self, seq: u16, flags: u8, channel: u16, data: Vec<u8>) -> Option<Packet> {
        self.player_id()?;
        Some(self.conn.build(Message::Voice { sender: 0, seq, flags, channel, data }))
    }

    /// B99: our ambient entities as host, split into messages of [`MAX_AMBIENT_PER_MSG`]. Empty until
    /// joined.
    pub fn send_ambient(&mut self, entities: &[AmbientEntity], now_us: u64) -> Vec<Packet> {
        if self.player_id().is_none() {
            return Vec::new();
        }
        entities
            .chunks(MAX_AMBIENT_PER_MSG)
            .map(|c| self.conn.build(Message::Ambient { time_us: now_us, entities: c.to_vec() }))
            .collect()
    }

    /// Queues a reliable event (Chat, ...). It rides on the next packets until acked.
    pub fn send_event(&mut self, ev: Event) {
        self.conn.send_event(ev);
    }

    /// A Bye to send when leaving. The link is closed afterwards.
    pub fn bye(&mut self) -> Packet {
        let p = if self.player_id().is_some() { self.conn.build(Message::Bye { reason: 0 }) } else { raw(Message::Bye { reason: 0 }) };
        self.state = LinkState::Closed;
        p
    }

    /// A Bye that can be sent later without the link (B92 clean leave): numbered `PARTING_AHEAD`
    /// past the next packet, so the server still takes it after up to that many more packets. The
    /// client core refreshes it while joined and sends it from `DLL_PROCESS_DETACH`, when the net
    /// thread is already gone. `None` until joined.
    pub fn parting_bye(&self) -> Option<Packet> {
        self.player_id()?;
        Some(self.conn.build_detached(Message::Bye { reason: 0 }, PARTING_AHEAD))
    }

    /// Takes in a packet from the server. Returns what happened and packets to send right away.
    pub fn receive(&mut self, p: Packet, now_us: u64) -> (Vec<Packet>, Vec<LinkEvent>) {
        let mut out = Vec::new();
        let mut evs = Vec::new();
        match (&self.state, p.msg) {
            (LinkState::Connecting, Message::Challenge { salt }) => {
                self.last_heard_us = Some(now_us);
                self.salt = Some(salt);
                self.last_hello_us = Some(now_us);
                out.push(self.hello());
            }
            (LinkState::Connecting, Message::Refuse { reason, text }) => {
                self.state = LinkState::Refused { reason, text: text.clone() };
                evs.push(LinkEvent::Refused { reason, text });
            }
            // A Welcome while joined with a different session: the server started over (it took
            // a late Hello for a restart). Start over with it.
            (LinkState::Connecting, Message::Welcome { player_id, players, .. })
            | (LinkState::Joined { .. }, Message::Welcome { player_id, players, .. })
                if p.header.session != self.conn.session || self.state == LinkState::Connecting =>
            {
                self.last_heard_us = Some(now_us);
                // The server starts a fresh Connection for us at Welcome; so do we.
                self.conn = Connection::new(p.header.session);
                self.peer_time = [None; 256];
                self.state = LinkState::Joined { player_id };
                evs.push(LinkEvent::Joined { player_id, players });
                self.last_ping_us = Some(now_us);
                out.push(self.conn.build(Message::Ping { t0: now_us }));
            }
            (LinkState::Joined { .. }, msg) => {
                if p.header.session != self.conn.session {
                    return (out, evs);
                }
                // Same-session Welcome resent after we joined (our first packets were lost): it
                // goes through `receive` like any packet and is otherwise ignored.
                let pkt = Packet { header: p.header, events: p.events, msg };
                let Some(r) = self.conn.receive(pkt) else { return (out, evs) };
                self.last_heard_us = Some(now_us);
                evs.extend(r.events.into_iter().map(LinkEvent::Event));
                match r.msg {
                    Message::Pong { t0, t1 } => self.clock.add(t0, t1, now_us),
                    Message::Snapshot { server_time_us, players } => {
                        // Not "newest packet only": a late batch of the same (or an older) tick
                        // still carries the newest state of the players in it (B97).
                        let fresh: Vec<SnapshotEntry> = players
                            .into_iter()
                            .filter(|e| {
                                let t = &mut self.peer_time[e.id as usize];
                                let keep = t.is_none_or(|old| server_time_us > old);
                                if keep {
                                    *t = Some(server_time_us);
                                }
                                keep
                            })
                            .collect();
                        // An empty snapshot (nobody else on) only from the newest packet, as before.
                        if !fresh.is_empty() || r.newest {
                            evs.push(LinkEvent::Snapshot { server_time_us, players: fresh });
                        }
                    }
                    Message::Ambient { time_us, entities } => {
                        if self.ambient_time.is_none_or(|t| time_us >= t) {
                            self.ambient_time = Some(time_us);
                            evs.push(LinkEvent::Ambient { server_time_us: time_us, entities });
                        }
                    }
                    Message::Voice { sender, seq, flags, channel, data } => {
                        evs.push(LinkEvent::Voice { sender, seq, flags, channel, data });
                    }
                    Message::Bye { .. } => {
                        self.state = LinkState::Closed;
                        evs.push(LinkEvent::Closed);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        (out, evs)
    }
}

/// A packet outside any session (Hello, Challenge, Refuse, a Bye before joining).
/// How far ahead `parting_bye` numbers its packet (well inside half the u16 sequence space).
pub const PARTING_AHEAD: u16 = 4096;

pub fn raw(msg: Message) -> Packet {
    Packet { header: Header::default(), events: Vec::new(), msg }
}
