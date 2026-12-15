//! `Connection`: one end of a peer link, with no I/O of its own. It stamps outgoing packets
//! (`seq`, `ack`, `ackbits`, reliable part) and makes sense of incoming ones (duplicates, stale
//! packets, acks, in-order reliable delivery). The caller owns the socket and the clock.

use std::collections::{BTreeMap, VecDeque};

use revived_proto::{Event, Header, Message, Packet, MAX_PACKET, MAX_RELIABLE_IN_FLIGHT};

use crate::seq::{seq_diff, seq_newer};

/// How many sent packets we remember for acks. Must cover `ackbits` (32) plus slack.
const SENT_WINDOW: usize = 256;
/// Bytes kept free in a packet for the header and reliable-part count.
const RELIABLE_OVERHEAD: usize = 1;
/// Largest gap ahead of the next expected `rseq` we buffer. The sender has at most 8 in flight.
const RECV_WINDOW: i32 = 1024;

#[derive(Clone, Copy, Default)]
struct Sent {
    seq: u16,
    valid: bool,
    rseqs: [u16; MAX_RELIABLE_IN_FLIGHT],
    count: u8,
}

/// What an incoming packet turned into.
#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    pub msg: Message,
    /// Reliable events now deliverable, in order. They may come from earlier packets that were
    /// waiting on a gap.
    pub events: Vec<Event>,
    /// False if a newer packet already arrived. Newest-wins messages (State, Snapshot) should
    /// then be ignored, or fed to an `InterpBuffer`, which sorts by time anyway.
    pub newest: bool,
}

/// Counters for logs and perf.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub sent: u64,
    pub received: u64,
    pub duplicates: u64,
    pub stale: u64,
    pub acked: u64,
    pub events_sent: u64,
    pub events_delivered: u64,
}

pub struct Connection {
    pub session: u32,
    next_seq: u16,
    sent: Box<[Sent; SENT_WINDOW]>,
    /// Newest seq received from the peer and which of the 32 before it arrived.
    remote_seq: Option<u16>,
    recv_bits: u32,
    next_rseq: u16,
    in_flight: VecDeque<(u16, Event)>,
    queued: VecDeque<Event>,
    next_expected_rseq: u16,
    early: BTreeMap<u16, Event>,
    pub stats: Stats,
}

/// Events that go ahead of queued bulk data (see [`Connection::send_event`]).
fn urgent(ev: &Event) -> bool {
    matches!(
        ev,
        Event::WorldObject { .. }
            | Event::Shot { .. }
            | Event::Hit { .. }
            | Event::Wanted { .. }
            | Event::Outfit { .. }
            | Event::Chat { .. }
            | Event::PvpState { .. }
            | Event::PluginRpc { .. }
            | Event::StateBag { .. }
            | Event::ClientAction { .. }
            | Event::ResourceManifest { .. }
    )
}

impl Connection {
    pub fn new(session: u32) -> Self {
        Self {
            session,
            next_seq: 0,
            sent: Box::new([Sent::default(); SENT_WINDOW]),
            remote_seq: None,
            recv_bits: 0,
            next_rseq: 0,
            in_flight: VecDeque::new(),
            queued: VecDeque::new(),
            next_expected_rseq: 0,
            early: BTreeMap::new(),
            stats: Stats::default(),
        }
    }

    /// Queues a reliable event. It rides in every packet from now until acked.
    pub fn send_event(&mut self, ev: Event) {
        // A123 (c93-81-dry: a broken display case reached a player who had just walked into the area 5 to
        // 18 s late, behind the area's ped outfits): what a player does goes ahead of bulk world data still
        // waiting here. Only events that name their subject on their own (no ambient key, whose meaning
        // depends on the AmbientHost before it) may jump, and they keep their order among themselves.
        if urgent(&ev) {
            let at = self.queued.iter().position(|q| !urgent(q)).unwrap_or(self.queued.len());
            self.queued.insert(at, ev);
        } else {
            self.queued.push_back(ev);
        }
        self.fill_in_flight();
    }

    /// True once any packet from the peer has been taken in.
    pub fn heard_from_peer(&self) -> bool {
        self.remote_seq.is_some()
    }

    /// Reliable events not yet acked, in flight or queued.
    pub fn unacked_events(&self) -> usize {
        self.in_flight.len() + self.queued.len()
    }

    fn fill_in_flight(&mut self) {
        while self.in_flight.len() < MAX_RELIABLE_IN_FLIGHT {
            let Some(ev) = self.queued.pop_front() else { break };
            self.in_flight.push_back((self.next_rseq, ev));
            self.next_rseq = self.next_rseq.wrapping_add(1);
            self.stats.events_sent += 1;
        }
    }

    /// A packet around `msg` numbered `ahead` past the next one, built without touching any state
    /// (B92 parting Bye). The peer takes it as its newest packet as long as fewer than `ahead`
    /// packets are sent after it is built, and `ahead` stays below half the sequence space.
    pub fn build_detached(&self, msg: Message, ahead: u16) -> Packet {
        let header = Header {
            session: self.session,
            seq: self.next_seq.wrapping_add(ahead),
            ack: self.remote_seq.unwrap_or(u16::MAX),
            ack_bits: if self.remote_seq.is_some() { self.recv_bits } else { 0 },
        };
        Packet { header, events: Vec::new(), msg }
    }

    /// Builds the next outgoing packet around `msg`, with acks and every in-flight event that fits.
    pub fn build(&mut self, msg: Message) -> Packet {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        let header = Header {
            session: self.session,
            seq,
            ack: self.remote_seq.unwrap_or(u16::MAX),
            ack_bits: if self.remote_seq.is_some() { self.recv_bits } else { 0 },
        };
        let mut p = Packet { header, events: Vec::new(), msg };
        let base = p.encode().map(|b| b.len()).unwrap_or(MAX_PACKET);
        let mut room = MAX_PACKET.saturating_sub(base + RELIABLE_OVERHEAD);
        let mut rec = Sent { seq, valid: true, ..Default::default() };
        for (rseq, ev) in &self.in_flight {
            let n = ev.wire_len();
            if n > room {
                break;
            }
            room -= n;
            rec.rseqs[rec.count as usize] = *rseq;
            rec.count += 1;
            p.events.push((*rseq, ev.clone()));
        }
        self.sent[seq as usize % SENT_WINDOW] = rec;
        self.stats.sent += 1;
        p
    }

    /// Takes in a packet from the peer. `None` for a duplicate or a packet too old to place.
    pub fn receive(&mut self, p: Packet) -> Option<Received> {
        self.stats.received += 1;
        self.process_acks(p.header.ack, p.header.ack_bits);

        let seq = p.header.seq;
        let newest = match self.remote_seq {
            None => {
                self.remote_seq = Some(seq);
                self.recv_bits = 0;
                true
            }
            Some(r) if seq_newer(seq, r) => {
                let d = seq_diff(seq, r) as u32;
                self.recv_bits = if d > 32 { 0 } else { ((self.recv_bits as u64) << d | 1u64 << (d - 1)) as u32 };
                self.remote_seq = Some(seq);
                true
            }
            Some(r) if seq == r => {
                self.stats.duplicates += 1;
                return None;
            }
            Some(r) => {
                let d = seq_diff(r, seq) as u32; // 1.. behind
                if d > 32 {
                    self.stats.stale += 1;
                    return None;
                }
                let bit = 1u32 << (d - 1);
                if self.recv_bits & bit != 0 {
                    self.stats.duplicates += 1;
                    return None;
                }
                self.recv_bits |= bit;
                false
            }
        };

        for (rseq, ev) in p.events {
            let ahead = seq_diff(rseq, self.next_expected_rseq);
            if (0..RECV_WINDOW).contains(&ahead) {
                self.early.entry(rseq).or_insert(ev);
            }
        }
        let mut events = Vec::new();
        while let Some(ev) = self.early.remove(&self.next_expected_rseq) {
            events.push(ev);
            self.next_expected_rseq = self.next_expected_rseq.wrapping_add(1);
        }
        self.stats.events_delivered += events.len() as u64;
        Some(Received { msg: p.msg, events, newest })
    }

    fn process_acks(&mut self, ack: u16, bits: u32) {
        let ack_one = |s: u16, this: &mut Self| {
            let slot = &mut this.sent[s as usize % SENT_WINDOW];
            if slot.valid && slot.seq == s {
                slot.valid = false;
                this.stats.acked += 1;
                let acked = &slot.rseqs[..slot.count as usize];
                this.in_flight.retain(|(r, _)| !acked.contains(r));
            }
        };
        ack_one(ack, self);
        for i in 0..32 {
            if bits & (1 << i) != 0 {
                ack_one(ack.wrapping_sub(i + 1), self);
            }
        }
        self.fill_in_flight();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ping(c: &mut Connection) -> Packet {
        c.build(Message::Ping { t0: 0 })
    }

    #[test]
    fn acks_and_bits_track_what_arrived() {
        let (mut a, mut b) = (Connection::new(9), Connection::new(9));
        let p0 = ping(&mut a);
        let _lost = ping(&mut a);
        let p2 = ping(&mut a);
        assert!(b.receive(p0).unwrap().newest);
        assert!(b.receive(p2).unwrap().newest);
        let reply = ping(&mut b);
        assert_eq!(reply.header.session, 9);
        assert_eq!(reply.header.ack, 2);
        assert_eq!(reply.header.ack_bits, 0b10, "seq 0 arrived, seq 1 didn't");
        a.receive(reply);
        assert_eq!(a.stats.acked, 2);
    }

    #[test]
    fn duplicates_and_late_packets() {
        let (mut a, mut b) = (Connection::new(0), Connection::new(0));
        let p: Vec<_> = (0..40).map(|_| ping(&mut a)).collect();
        assert!(b.receive(p[5].clone()).unwrap().newest);
        assert!(b.receive(p[5].clone()).is_none());
        let late = b.receive(p[4].clone()).unwrap();
        assert!(!late.newest);
        assert!(b.receive(p[4].clone()).is_none());
        b.receive(p[39].clone()).unwrap();
        assert!(b.receive(p[6].clone()).is_none(), "33 behind: too old to place");
        assert_eq!((b.stats.duplicates, b.stats.stale), (2, 1));
    }

    #[test]
    fn events_resend_until_acked_then_stop() {
        let (mut a, mut b) = (Connection::new(0), Connection::new(0));
        a.send_event(Event::Leave { id: 3 });
        let lost = ping(&mut a);
        assert_eq!(lost.events.len(), 1);
        let p = ping(&mut a);
        assert_eq!(p.events, lost.events, "resent while unacked");
        assert_eq!(b.receive(p).unwrap().events, vec![Event::Leave { id: 3 }]);
        assert!(b.receive(lost).unwrap().events.is_empty(), "late copy not delivered twice");
        a.receive(ping(&mut b));
        assert_eq!(a.unacked_events(), 0);
        assert!(ping(&mut a).events.is_empty());
    }

    #[test]
    fn in_flight_limit_and_packet_size() {
        let mut a = Connection::new(0);
        for _ in 0..20 {
            a.send_event(Event::Chat { id: 1, text: "x".repeat(200) });
        }
        let p = ping(&mut a);
        assert!(p.events.len() <= MAX_RELIABLE_IN_FLIGHT);
        assert!(p.encode().unwrap().len() <= MAX_PACKET);
        assert_eq!(p.events.len(), 5, "five 206-byte chats fit beside a ping");
        assert_eq!(a.unacked_events(), 20);
    }

    #[test]
    fn urgent_events_go_ahead_of_queued_bulk() {
        let mut c = Connection::new(1);
        for k in 0..20u16 {
            c.send_event(Event::AmbientOutfit { key: k, items: vec![[1, 2]] });
        }
        c.send_event(Event::WorldObject { id: 0, model: 7, pos: [1.0, 2.0, 3.0], state: 1 });
        c.send_event(Event::Wanted { id: 0, level: 2 });
        // 8 outfits are in flight already; the two urgent events are next, in their own order.
        assert!(matches!(c.queued[0], Event::WorldObject { .. }));
        assert!(matches!(c.queued[1], Event::Wanted { .. }));
        assert!(matches!(c.queued[2], Event::AmbientOutfit { key: 8, .. }));
    }
}
