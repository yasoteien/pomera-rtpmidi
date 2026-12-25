// SPDX-License-Identifier: MIT
//! What the public version does differently from the original bridge.
use pomera_rtpmidi::engine::*;

struct Bench {
    e: Engine,
    seq: u16,
    ssrc: u32,
}

impl Bench {
    fn new(original: bool) -> Bench {
        let mut e = Engine::new(Options { original, ..Default::default() }, Box::new(|| 9));
        e.add_endpoint(1, "pomera A");
        Bench { e, seq: 0, ssrc: 7 }
    }
    fn from(&self, sock: Sock) -> std::net::SocketAddrV4 {
        format!("10.0.0.{}:{}", self.ssrc, if sock == Sock::Control { 50004 } else { 50005 }).parse().unwrap()
    }
    fn give(&mut self, sock: Sock, d: &[u8], now: i64) -> Vec<Action> {
        let mut out = Vec::new();
        self.e.tick(now, &mut out);
        self.e.datagram(1, sock, d, self.from(sock), now, &mut out);
        out
    }
    fn command(&self, kind: &[u8; 2], name: &[u8]) -> Vec<u8> {
        let mut d = vec![0xff, 0xff, kind[0], kind[1]];
        for n in [2, 100 + self.ssrc, self.ssrc] {
            d.extend(n.to_be_bytes());
        }
        d.extend(name);
        d
    }
    fn connect(&mut self, now: i64) -> Vec<Action> {
        let d = self.command(b"IN", b"iPhone\0");
        let mut out = self.give(Sock::Control, &d, now);
        out.extend(self.give(Sock::Data, &d, now));
        out
    }
    /// Tells the receiver that the sender's clock shows `remote` at `now`.
    fn sync(&mut self, remote: u64, now: i64) {
        let mut d = vec![0xff, 0xff, b'C', b'K'];
        d.extend(self.ssrc.to_be_bytes());
        d.extend([2, 0, 0, 0]);
        for t in [remote, now as u64, remote] {
            d.extend(t.to_be_bytes());
        }
        self.give(Sock::Data, &d, now);
    }
    fn midi(&mut self, list: &[u8], ts: u64, now: i64) -> Vec<Action> {
        let mut d = vec![0x80, 0x61];
        d.extend(self.seq.to_be_bytes());
        d.extend((ts as u32).to_be_bytes());
        d.extend(self.ssrc.to_be_bytes());
        d.push(list.len() as u8);
        d.extend(list);
        self.seq += 1;
        self.give(Sock::Data, &d, now)
    }
    fn run(&mut self, now: i64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.e.tick(now, &mut out);
        written(&out)
    }
}

fn written(a: &[Action]) -> Vec<Vec<u8>> {
    a.iter().filter_map(|a| if let Action::Write { data, .. } = a { Some(data.clone()) } else { None }).collect()
}
fn sent(a: &[Action], kind: &[u8; 2]) -> usize {
    a.iter().filter(|a| matches!(a, Action::Send { data, .. } if data[2..4] == *kind)).count()
}

const ON: [u8; 3] = [0x90, 60, 100];
const OFF: [u8; 3] = [0x80, 60, 64];

#[test]
fn plays_at_the_senders_time() {
    let mut b = Bench::new(false);
    assert_eq!(sent(&b.connect(1000), b"OK"), 2);
    assert_eq!(b.e.session(1).unwrap().peer_name, "iPhone");
    b.sync(501_000, 1000);
    assert!(written(&b.midi(&ON, 502_000, 1000)).is_empty());
    assert!(b.run(1999).is_empty());
    assert_eq!(b.run(2000), [ON]);
}

#[test]
fn a_sender_that_is_up_for_five_days_keeps_its_latency() {
    let remote = (1u64 << 32) + 70_000;
    for original in [true, false] {
        let mut b = Bench::new(original);
        b.connect(1000);
        b.sync(remote, 1000);
        b.midi(&ON, remote + 1000, 1000);
        assert_eq!(b.run(1001).len(), original as usize, "the original plays at once");
    }
}

#[test]
fn a_sender_whose_clock_wraps_keeps_its_latency() {
    let top = 1u64 << 32;
    let mut b = Bench::new(false);
    b.connect(1000);
    b.sync(top - 1000, 1000);
    b.midi(&ON, top - 1000, 1000);
    b.run(1001);
    b.sync(1000, 3000); // 32-bit CK: started again at 0
    b.midi(&OFF, 2000, 3000);
    assert!(b.run(3999).is_empty());
    assert_eq!(b.run(4000), [OFF]);
}

#[test]
fn a_clock_correction_does_not_reorder_notes() {
    for original in [true, false] {
        let mut b = Bench::new(original);
        b.connect(1000);
        b.sync(501_000, 1000);
        b.midi(&ON, 502_000, 1000);
        b.sync(501_110, 1100 - 40); // the measured offset moves by 5 ms
        b.midi(&OFF, 502_010, 1100);
        let got = b.run(5000);
        assert_eq!(got == [ON, OFF], !original);
    }
}

#[test]
fn a_broken_clock_does_not_hold_notes() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.sync(501_000, 1000);
    b.midi(&ON, 9_000_000, 1000);
    assert_eq!(b.run(1000 + TICKS_PER_SEC), [ON]);
}

#[test]
fn disconnecting_releases_notes_and_pedals() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.sync(1000, 1000);
    b.midi(&ON, 1000, 1000);
    b.midi(&[0xb0, 64, 127], 1000, 1000);
    b.run(1001);
    b.midi(&[0x90, 72, 1], 2000, 1002); // still waiting when the goodbye arrives
    let bye = b.command(b"BY", b"");
    let out = b.give(Sock::Control, &bye, 1003);
    assert_eq!(written(&out), [vec![0x90, 72, 1], OFF.to_vec(), vec![0x80, 72, 64], vec![0xb0, 64, 0]]);
    assert!(out.contains(&Action::Release { ep: 1 }));
    assert!(b.e.session(1).is_none());
}

#[test]
fn silence_after_ninety_seconds() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.midi(&ON, 0, 1000);
    b.run(1001);
    assert!(b.e.next_due().is_some());
    assert_eq!(b.run(1002 + 90 * TICKS_PER_SEC), [OFF]);
    assert!(b.e.next_due().is_none());
}

#[test]
fn a_second_sender_takes_over_and_the_first_is_told() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.sync(1000, 1000);
    b.midi(&ON, 1000, 1000);
    b.run(1001);
    b.ssrc = 8;
    b.seq = 500;
    let out = b.connect(1002);
    assert_eq!((sent(&out, b"BY"), sent(&out, b"OK")), (1, 2));
    assert_eq!(written(&out), [OFF]);
    assert_eq!(written(&b.midi(&ON, 5, 1003)).len() + b.run(1004).len(), 1);
}

#[test]
fn a_half_finished_connection_does_not_stop_the_music() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.sync(1000, 1000);
    b.midi(&ON, 1000, 1000);
    b.run(1001);
    // Another device asks on the control port only, again and again.
    b.ssrc = 8;
    for t in 0..5 {
        let d = b.command(b"IN", b"iPad\0");
        let out = b.give(Sock::Control, &d, 1002 + t);
        assert_eq!((sent(&out, b"OK"), sent(&out, b"BY"), written(&out).len()), (1, 0, 0));
    }
    // And one more sends a data invitation without the first step.
    b.ssrc = 9;
    let d = b.command(b"IN", b"x\0");
    assert!(b.give(Sock::Data, &d, 1010).is_empty());
    b.ssrc = 7;
    assert_eq!(b.e.session(1).unwrap().peer_name, "iPhone");
    b.midi(&OFF, 1020, 1011);
    assert_eq!(b.run(1020), [OFF]);
    // The iPad finishes: it takes over with the identity it was given first.
    b.ssrc = 8;
    let d = b.command(b"IN", b"iPad\0");
    let out = b.give(Sock::Data, &d, 1030);
    assert_eq!((sent(&out, b"OK"), sent(&out, b"BY")), (1, 1));
    assert_eq!(b.e.session(1).unwrap().peer_name, "iPad");
}

#[test]
fn a_waiting_device_can_finish_after_the_first_one_left() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.ssrc = 8;
    let hello = b.command(b"IN", b"iPad\0");
    b.give(Sock::Control, &hello, 1001);
    b.ssrc = 7;
    let bye = b.command(b"BY", b"");
    b.give(Sock::Control, &bye, 1002);
    b.ssrc = 8;
    assert_eq!(sent(&b.give(Sock::Data, &hello, 1003), b"OK"), 1);
    b.midi(&ON, 0, 1004);
    assert_eq!(b.run(1005), [ON]);
}

#[test]
fn a_packet_cut_inside_a_delta_time_is_dropped() {
    let mut b = Bench::new(false);
    b.connect(1000);
    assert!(written(&b.midi(&[0x90, 60, 1, 0x81], 0, 1000)).is_empty());
    b.midi(&ON, 0, 1000);
    assert_eq!(b.run(1001), [ON]);
}

#[test]
fn sysex_in_pieces() {
    let mut b = Bench::new(false);
    b.connect(1000);
    b.midi(&[0xf0, 1, 2, 0xf0], 0, 1000);
    b.midi(&[0xf7, 3, 0xf0], 0, 1000);
    b.midi(&[0xf7, 4, 0xf7], 0, 1000);
    assert_eq!(b.run(1001), [[0xf0, 1, 2, 3, 4, 0xf7]]);
}
