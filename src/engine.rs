// SPDX-License-Identifier: MIT
//! Sessions, clock mapping, packet ordering and scheduling. No I/O: the caller feeds datagrams and
//! the time, and carries out the returned actions. One tick is 100 microseconds.
use crate::proto::*;
use std::collections::{BTreeMap, BinaryHeap};
use std::net::{Ipv4Addr, SocketAddrV4};

pub const TICKS_PER_SEC: i64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sock {
    Control,
    Data,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Send { ep: u32, sock: Sock, to: SocketAddrV4, data: Vec<u8> },
    Write { ep: u32, data: Vec<u8> },
    /// The session ended; the MIDI output is free again.
    Release { ep: u32 },
    Log(String),
}

pub struct Options {
    pub reorder_window: i64,
    pub max_gap: i64,
    pub timeout: i64,
    pub max_queue: usize,
    /// Bytes waiting in all sessions together.
    pub max_bytes: usize,
    /// Behave exactly like the original Python bridge. Only the comparison test uses this.
    pub original: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { reorder_window: 30, max_gap: 4, timeout: 90 * TICKS_PER_SEC, max_queue: 8192, max_bytes: 4 << 20, original: false }
    }
}

#[derive(Default)]
struct Reorder {
    expected: Option<i64>,
    pending: BTreeMap<i64, (Packet, i64)>,
}

struct Ordered {
    seq: i64,
    packet: Packet,
    gap: i64,
}

impl Reorder {
    fn push(&mut self, p: Packet, now: i64, o: &Options) -> Vec<Ordered> {
        let expected = *self.expected.get_or_insert(p.sequence as i64);
        let seq = unwrap_u16(p.sequence, expected);
        if seq < expected || self.pending.contains_key(&seq) {
            return Vec::new();
        }
        self.pending.insert(seq, (p, now));
        self.drain(now, false, o)
    }

    fn drain(&mut self, now: i64, force: bool, o: &Options) -> Vec<Ordered> {
        let mut out = Vec::new();
        let Some(mut expected) = self.expected else { return out };
        let mut force = force;
        while let Some((&first, &(_, arrived))) = self.pending.iter().next() {
            let gap = first - expected;
            if gap > 0 {
                if !force || (now - arrived < o.reorder_window && gap < o.max_gap) {
                    break;
                }
                force = false; // give up on one gap per call
            }
            let (packet, _) = self.pending.remove(&first).unwrap();
            out.push(Ordered { seq: first, packet, gap: gap.max(0) });
            expected = first + 1;
        }
        self.expected = Some(expected);
        out
    }
}

/// Maps the sender's timestamps to local ticks.
#[derive(Default)]
struct Clock {
    last_remote: Option<i64>,
    remote_minus_local: f64,
    synchronized: bool,
    best: Option<Sample>,
}

/// A measured clock offset. The true one is within `error` ticks of it.
#[derive(Clone, Copy)]
struct Sample {
    offset: f64,
    error: f64,
    at: i64,
}

impl Sample {
    /// Two clocks drift apart by up to 100 ppm, so an old measurement is worth less.
    fn error_at(&self, now: i64) -> f64 {
        self.error + (now - self.at).max(0) as f64 * 1e-4
    }
}

impl Clock {
    fn observe(&mut self, ts: u32, now: i64, original: bool) -> i64 {
        let remote = match self.last_remote {
            None if !self.synchronized => {
                self.remote_minus_local = (ts as i64 - now) as f64;
                ts as i64
            }
            None if original => ts as i64,
            Some(last) if original => unwrap_u32(ts, last),
            // RTP carries only 32 bits, which wrap after five days. Place the value near the
            // sender's clock as CK reported it, whether that has 64 bits or wraps too.
            _ => unwrap_u32(ts, now + self.remote_minus_local as i64),
        };
        self.last_remote = Some(remote);
        (remote as f64 - self.remote_minus_local).round_ties_even() as i64
    }

    /// `a` and `c` were read on one side, `b` on the other in between.
    fn middle(a: u64, c: u64) -> f64 {
        (a as u128 + c as u128) as f64 / 2.0
    }

    fn set(&mut self, remote_minus_local: f64) {
        if remote_minus_local.abs() > (1u64 << 52) as f64 {
            return; // no real clock is that far away
        }
        self.remote_minus_local = remote_minus_local;
        self.synchronized = true;
    }

    /// One exchange says where the other clock is only to within half its round trip: nobody knows
    /// which leg was slow. Taking every one as exact made the music late by half of any network
    /// delay until the next exchange, so a worse measurement does not replace a better one, unless
    /// the two cannot both be true. Then the sender's clock has jumped, for example in sleep.
    fn measured(&mut self, offset: f64, round_trip: i128, now: i64) {
        if round_trip < 0 {
            return;
        }
        let new = Sample { offset, error: round_trip as f64 / 2.0 + 1.0, at: now };
        if let Some(best) = self.best {
            let old = best.error_at(now);
            if new.error > old && (new.offset - best.offset).abs() <= new.error + old {
                return;
            }
        }
        self.best = Some(new);
        self.set(offset);
    }

    /// Not known to within 25 ms.
    fn uncertain(&self, now: i64) -> bool {
        self.best.is_none_or(|b| b.error_at(now) > 250.0)
    }
}

struct Session {
    token: u32,
    remote_ssrc: u32,
    local_ssrc: u32,
    name: String,
    control: Option<SocketAddrV4>,
    data: Option<SocketAddrV4>,
    /// Both invitations (control and data) were answered.
    data_invited: bool,
    last_activity: i64,
    last_probe: i64,
    /// Early clock exchanges asked for because the clock was still uncertain.
    early_probes: u8,
    feedback: Option<i64>,
    generation: u64,
    // stream
    reorder: Reorder,
    clock: Clock,
    sysex: Sysex,
    state: MidiState,
    first_packet: bool,
    last_seq: Option<i64>,
    needs_recovery: bool,
    /// What was really written, to silence it when the session ends.
    written: MidiState,
    last_due: i64,
}

struct Endpoint {
    name: String,
    session: Option<Session>,
    /// Has invited on the control port while another sender is playing. It takes over when it
    /// invites on the data port too, so a half-finished connection does not stop the music.
    candidate: Option<Session>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Scheduled {
    due: i64,
    order: u64,
    ep: u32,
    generation: u64,
    data: Vec<u8>,
}

pub struct Engine {
    pub options: Options,
    endpoints: BTreeMap<u32, Endpoint>,
    queue: BinaryHeap<std::cmp::Reverse<Scheduled>>,
    queued_bytes: usize,
    order: u64,
    generation: u64,
    random: Box<dyn FnMut() -> u32>,
}

pub struct SessionInfo<'a> {
    pub peer_name: &'a str,
    pub peer: Ipv4Addr,
}

fn invitation_reply(kind: &[u8; 2], token: u32, ssrc: u32) -> Vec<u8> {
    let mut v = vec![0xff, 0xff, kind[0], kind[1]];
    for n in [2, token, ssrc] {
        v.extend_from_slice(&n.to_be_bytes());
    }
    v
}

fn accept(token: u32, ssrc: u32, name: &str) -> Vec<u8> {
    let mut v = invitation_reply(b"OK", token, ssrc);
    v.extend_from_slice(name.as_bytes());
    v.push(0);
    v
}

fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(64).collect()
}

fn clock_packet(ssrc: u32, count: u8, t: [u64; 3]) -> Vec<u8> {
    let mut v = vec![0xff, 0xff, b'C', b'K'];
    v.extend_from_slice(&ssrc.to_be_bytes());
    v.extend_from_slice(&[count, 0, 0, 0]);
    for n in t {
        v.extend_from_slice(&n.to_be_bytes());
    }
    v
}

impl Session {
    fn new(token: u32, remote_ssrc: u32, local_ssrc: u32, generation: u64, now: i64) -> Session {
        Session {
            token,
            remote_ssrc,
            local_ssrc,
            name: String::new(),
            control: None,
            data: None,
            data_invited: false,
            last_activity: now,
            last_probe: 0,
            early_probes: 0,
            feedback: None,
            generation,
            reorder: Reorder::default(),
            clock: Clock::default(),
            sysex: Sysex::default(),
            state: MidiState::default(),
            first_packet: true,
            last_seq: None,
            needs_recovery: false,
            written: MidiState::default(),
            last_due: 0,
        }
    }

    fn connected(&self) -> bool {
        self.control.is_some() && self.data_invited
    }

    fn next_probe(&self, original: bool) -> i64 {
        let early = !original && self.early_probes < 5 && self.clock.uncertain(self.last_probe);
        self.last_probe + if early { 2 } else { 30 } * TICKS_PER_SEC
    }
}

impl Engine {
    pub fn new(options: Options, random: Box<dyn FnMut() -> u32>) -> Self {
        Engine { options, endpoints: BTreeMap::new(), queue: BinaryHeap::new(), queued_bytes: 0, order: 0, generation: 0, random }
    }

    pub fn add_endpoint(&mut self, ep: u32, name: &str) {
        self.endpoints.insert(ep, Endpoint { name: name.into(), session: None, candidate: None });
    }

    pub fn remove_endpoint(&mut self, ep: u32, now: i64, out: &mut Vec<Action>) {
        self.end(ep, "the output is gone", true, now, out);
        self.endpoints.remove(&ep);
    }

    pub fn session(&self, ep: u32) -> Option<SessionInfo<'_>> {
        let s = self.endpoints.get(&ep)?.session.as_ref()?;
        let peer = s.control.or(s.data)?;
        s.connected().then(|| SessionInfo { peer_name: &s.name, peer: *peer.ip() })
    }

    /// Time of the next thing to do; None when there is nothing before the next datagram.
    pub fn next_due(&self) -> Option<i64> {
        let mut t = self.queue.peek().map(|s| s.0.due);
        for s in self.endpoints.values().filter_map(|e| e.session.as_ref()) {
            let mut near = |x: i64| t = Some(t.map_or(x, |t| t.min(x)));
            near(s.last_activity + self.options.timeout + 1);
            if s.connected() {
                near(s.next_probe(self.options.original));
            }
            if let Some((&first, &(_, arrived))) = s.reorder.pending.iter().next() {
                let gap = first - s.reorder.expected.unwrap_or(first);
                near(if gap >= self.options.max_gap { arrived } else { arrived + self.options.reorder_window });
            }
        }
        t
    }

    pub fn tick(&mut self, now: i64, out: &mut Vec<Action>) {
        let ids: Vec<u32> = self.endpoints.keys().copied().collect();
        for &ep in &ids {
            let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) else { continue };
            if now - s.last_activity > self.options.timeout {
                self.end(ep, "no answer from the sender", false, now, out);
                continue;
            }
            if let (true, Some(to)) = (s.connected(), s.data) {
                if now >= s.next_probe(self.options.original) {
                    if now - s.last_probe < 30 * TICKS_PER_SEC {
                        s.early_probes += 1;
                    }
                    s.last_probe = now;
                    let data = clock_packet(s.local_ssrc, 0, [now as u64, 0, 0]);
                    out.push(Action::Send { ep, sock: Sock::Data, to, data });
                }
            }
        }
        for &ep in &ids {
            if let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) {
                let ready = s.reorder.drain(now, true, &self.options);
                self.play(ep, ready, now, out);
            }
        }
        while self.queue.peek().is_some_and(|s| s.0.due <= now) {
            let item = self.queue.pop().unwrap().0;
            self.queued_bytes -= item.data.len();
            self.write(item, out);
        }
    }

    fn write(&mut self, item: Scheduled, out: &mut Vec<Action>) {
        let Some(s) = self.endpoints.get_mut(&item.ep).and_then(|e| e.session.as_mut()) else { return };
        if s.generation == item.generation {
            s.written.apply(&item.data);
            out.push(Action::Write { ep: item.ep, data: item.data });
        }
    }

    /// The caller could not write to the output. State is rebuilt from the next journal.
    pub fn output_lost(&mut self, ep: u32) {
        self.generation += 1;
        let generation = self.generation;
        if let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) {
            s.generation = generation;
            s.sysex.reset();
            s.state.reset();
            s.written.reset();
            s.needs_recovery = true;
        }
    }

    fn schedule(&mut self, ep: u32, data: Vec<u8>, mut due: i64, now: i64, out: &mut Vec<Action>) {
        let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) else { return };
        let full = !self.options.original && self.queued_bytes + data.len() > self.options.max_bytes;
        if full || self.queue.len() >= self.options.max_queue {
            out.push(Action::Log("too many waiting MIDI messages; one was dropped".into()));
            return;
        }
        if !self.options.original {
            // A clock correction must not let a note-off overtake its note-on, and a broken
            // clock must not hold messages for long.
            due = due.min(now + TICKS_PER_SEC).max(s.last_due);
            s.last_due = due;
        }
        self.order += 1;
        self.queued_bytes += data.len();
        self.queue.push(std::cmp::Reverse(Scheduled { due, order: self.order, ep, generation: s.generation, data }));
    }

    fn play(&mut self, ep: u32, ready: Vec<Ordered>, now: i64, out: &mut Vec<Action>) {
        for o in ready {
            let original = self.options.original;
            let mut events: Vec<(Vec<u8>, i64)> = Vec::new();
            let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) else { return };
            if s.first_packet || o.gap > 0 || s.needs_recovery {
                let lost = o.gap > 0 || s.needs_recovery;
                match o.packet.journal.as_deref().map(parse_journal) {
                    Some(Ok(j)) => {
                        let covers = s.last_seq.is_none_or(|last| {
                            let c = unwrap_u16(j.checkpoint, o.seq);
                            c < o.seq && c <= last + 1
                        });
                        if o.gap == 0 || covers {
                            events.extend(j.recover(&mut s.state).into_iter().map(|m| (m, now)));
                            s.needs_recovery = false;
                        } else {
                            out.push(Action::Log("packets were lost and the journal does not cover them".into()));
                        }
                    }
                    _ if lost => out.push(Action::Log("packets were lost and there is no usable journal".into())),
                    _ => {}
                }
            }
            match decode_midi_list(&o.packet.midi_list, o.packet.initial_delta) {
                Ok(commands) => {
                    let mut due = s.clock.observe(o.packet.timestamp, now, original);
                    for c in commands {
                        due += c.delta;
                        if matches!(c.data[0], 0xf0 | 0xf7) {
                            match s.sysex.consume(&c.data) {
                                Ok(Some(m)) => events.push((m, now.max(due))),
                                Ok(None) => {}
                                Err(e) => {
                                    out.push(Action::Log(format!("dropped the rest of a packet: {e}")));
                                    s.sysex.reset();
                                    break;
                                }
                            }
                        } else {
                            s.state.apply(&c.data);
                            events.push((c.data, now.max(due)));
                        }
                    }
                }
                Err(e) => out.push(Action::Log(format!("dropped a packet: {e}"))),
            }
            s.first_packet = false;
            s.last_seq = Some(o.seq);
            for (data, due) in events {
                self.schedule(ep, data, due, now, out);
            }
        }
    }

    /// Ends a session. What is still waiting is played at once, then sounding notes are released.
    fn end(&mut self, ep: u32, why: &str, tell_peer: bool, now: i64, out: &mut Vec<Action>) {
        if self.endpoints.get(&ep).is_none_or(|e| e.session.is_none()) {
            return;
        }
        if !self.options.original {
            let (mine, rest): (Vec<_>, Vec<_>) = self.queue.drain().map(|r| r.0).partition(|i| i.ep == ep);
            self.queue = rest.into_iter().map(std::cmp::Reverse).collect();
            let mut mine = mine;
            mine.sort();
            for item in mine {
                self.queued_bytes -= item.data.len();
                self.write(item, out);
            }
        }
        let _ = now;
        let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.take()) else { return };
        if !self.options.original {
            out.extend(s.written.silence().into_iter().map(|data| Action::Write { ep, data }));
            if let (true, Some(to)) = (tell_peer, s.control) {
                out.push(Action::Send { ep, sock: Sock::Control, to, data: invitation_reply(b"BY", s.token, s.local_ssrc) });
            }
        }
        if s.connected() {
            out.push(Action::Log(format!("disconnected: {} ({why})", s.name)));
        }
        out.push(Action::Release { ep });
    }

    pub fn end_all(&mut self, why: &str, now: i64, out: &mut Vec<Action>) {
        for ep in self.endpoints.keys().copied().collect::<Vec<_>>() {
            self.end(ep, why, true, now, out);
        }
    }

    pub fn datagram(&mut self, ep: u32, sock: Sock, d: &[u8], from: SocketAddrV4, now: i64, out: &mut Vec<Action>) {
        if !self.endpoints.contains_key(&ep) {
            return;
        }
        if d.starts_with(&[0xff, 0xff]) {
            match d.get(2..4) {
                Some(b"IN") => self.invitation(ep, sock, d, from, now, out),
                Some(b"BY") => self.goodbye(ep, d, from, now, out),
                Some(b"CK") => self.clock(ep, sock, d, from, now, out),
                _ => {}
            }
            return;
        }
        if sock != Sock::Data {
            return;
        }
        let Ok(p) = parse_packet(d) else { return };
        let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) else { return };
        let Some(control) = s.control else { return };
        if s.remote_ssrc != p.ssrc || control.ip() != from.ip() {
            return;
        }
        s.last_activity = now;
        s.data = Some(from);
        let sequence = p.sequence;
        let ready = s.reorder.push(p, now, &self.options);
        self.play(ep, ready, now, out);

        // Receiver feedback: the sender may drop journal entries up to this number.
        let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) else { return };
        let seq = match s.feedback {
            None => sequence as i64,
            Some(last) => {
                let x = unwrap_u16(sequence, last);
                if x <= last {
                    return;
                }
                x
            }
        };
        s.feedback = Some(seq);
        let mut data = vec![0xff, 0xff, b'R', b'S'];
        data.extend_from_slice(&s.local_ssrc.to_be_bytes());
        data.extend_from_slice(&(seq as u32).to_be_bytes());
        out.push(Action::Send { ep, sock: Sock::Control, to: control, data });
    }

    fn invitation(&mut self, ep: u32, sock: Sock, d: &[u8], from: SocketAddrV4, now: i64, out: &mut Vec<Action>) {
        if d.len() < 16 {
            return;
        }
        let (version, token, ssrc) = (be32(d, 4), be32(d, 8), be32(d, 12));
        let name = d[16..].split(|b| *b == 0).next().and_then(|n| std::str::from_utf8(n).ok());
        let Some(name) = name.filter(|_| version == 2 && d[16..].contains(&0)) else {
            out.push(Action::Send { ep, sock, to: from, data: invitation_reply(b"NO", token, 0) });
            return;
        };
        let is_same = |s: &Session| s.token == token && s.remote_ssrc == ssrc;
        let current = self.endpoints[&ep].session.as_ref();
        if current.is_some_and(|s| !is_same(s)) {
            if current.is_some_and(|s| s.connected()) && !self.options.original {
                let known = self.endpoints[&ep].candidate.as_ref().is_some_and(is_same);
                if sock == Sock::Control {
                    if !known {
                        self.generation += 1;
                        let c = Session::new(token, ssrc, (self.random)(), self.generation, now);
                        self.endpoints.get_mut(&ep).unwrap().candidate = Some(c);
                    }
                    let e = self.endpoints.get_mut(&ep).unwrap();
                    let c = e.candidate.as_mut().unwrap();
                    c.name = clean_name(name);
                    c.control = Some(from);
                    let data = accept(token, c.local_ssrc, &e.name);
                    out.push(Action::Send { ep, sock, to: from, data });
                    return;
                }
                if !known {
                    return; // the data port comes second
                }
            }
            self.end(ep, "another sender connected", true, now, out);
        }
        // Go on with what was agreed on the control port, also when the other sender left meanwhile.
        let e = self.endpoints.get_mut(&ep).unwrap();
        if e.session.is_none() {
            e.session = e.candidate.take().filter(is_same);
        }
        self.generation += 1;
        // The original restarted at 0, so notes waiting for a previous sender leaked into the next session.
        let generation = if self.options.original { 0 } else { self.generation };
        let e = self.endpoints.get_mut(&ep).unwrap();
        if e.session.is_none() {
            e.session = Some(Session::new(token, ssrc, (self.random)(), generation, now));
        }
        let s = e.session.as_mut().unwrap();
        s.name = clean_name(name);
        s.last_activity = now;
        let data = accept(token, s.local_ssrc, &e.name);
        out.push(Action::Send { ep, sock, to: from, data });
        let known = s.connected();
        match sock {
            Sock::Control => s.control = Some(from),
            Sock::Data => {
                s.data = Some(from);
                s.data_invited = true;
            }
        }
        if !known && s.connected() {
            out.push(Action::Log(format!("connected: {} -> {}", s.name, e.name)));
        }
    }

    fn goodbye(&mut self, ep: u32, d: &[u8], from: SocketAddrV4, now: i64, out: &mut Vec<Action>) {
        if d.len() < 16 || be32(d, 4) != 2 {
            return;
        }
        let Some(s) = self.endpoints[&ep].session.as_ref() else { return };
        if s.token == be32(d, 8) && s.remote_ssrc == be32(d, 12) && s.control.is_some_and(|c| c.ip() == from.ip()) {
            self.end(ep, "the sender disconnected", false, now, out);
        }
    }

    fn clock(&mut self, ep: u32, sock: Sock, d: &[u8], from: SocketAddrV4, now: i64, out: &mut Vec<Action>) {
        if d.len() < 20 {
            return;
        }
        let Some(s) = self.endpoints.get_mut(&ep).and_then(|e| e.session.as_mut()) else { return };
        if s.remote_ssrc != be32(d, 4) || s.control.is_none_or(|c| c.ip() != from.ip()) {
            return;
        }
        s.last_activity = now;
        let t1 = be64(d, 12);
        let mut reply = |count, t| {
            let data = clock_packet(s.local_ssrc, count, t);
            out.push(Action::Send { ep, sock, to: from, data });
        };
        let original = self.options.original;
        let mut measured = |offset, round_trip| {
            if original {
                s.clock.set(offset);
            } else {
                s.clock.measured(offset, round_trip, now);
            }
        };
        match d[8] {
            0 => reply(1, [t1, now as u64, 0]),
            1 if d.len() >= 28 => {
                let t2 = be64(d, 20);
                reply(2, [t1, t2, now as u64]);
                measured(-(Clock::middle(t1, now as u64) - t2 as f64), now as i128 - t1 as i128);
            }
            2 if d.len() >= 36 => {
                let t3 = be64(d, 28);
                measured(Clock::middle(t1, t3) - be64(d, 20) as f64, t3 as i128 - t1 as i128);
            }
            _ => {}
        }
    }
}
