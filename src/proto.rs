// SPDX-License-Identifier: MIT
//! Wire formats: RTP header, MIDI command list, recovery journal (RFC 6295).
use std::collections::{BTreeMap, HashMap};

pub type Result<T> = std::result::Result<T, String>;

fn err<T>(m: impl Into<String>) -> Result<T> {
    Err(m.into())
}

pub fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}
pub fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
pub fn be64(d: &[u8], o: usize) -> u64 {
    (be32(d, o) as u64) << 32 | be32(d, o + 4) as u64
}

/// Extend a counter of `bits` bits to the value nearest to `reference`.
fn unwrap_bits(value: i64, reference: i64, bits: u32) -> i64 {
    let span = 1i64 << bits;
    let mut c = (reference & !(span - 1)) | value;
    if c - reference > span / 2 {
        c -= span;
    } else if reference - c > span / 2 {
        c += span;
    }
    c
}
pub fn unwrap_u16(value: u16, reference: i64) -> i64 {
    unwrap_bits(value as i64, reference, 16)
}
pub fn unwrap_u32(value: u32, reference: i64) -> i64 {
    unwrap_bits(value as i64, reference, 32)
}

fn read_delta(d: &[u8], mut o: usize) -> Result<(i64, usize)> {
    let mut v = 0i64;
    for _ in 0..4 {
        let Some(&b) = d.get(o) else { return err("delta time is truncated") };
        o += 1;
        v = v << 7 | (b & 0x7f) as i64;
        if b & 0x80 == 0 {
            return Ok((v, o));
        }
    }
    err("delta time uses more than four octets")
}

/// One command and its delta from the previous one.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub delta: i64,
    pub data: Vec<u8>,
}

fn command_length(status: u8) -> usize {
    match status {
        0xc0..=0xdf | 0xf1 | 0xf3 => 2,
        0x80..=0xef | 0xf2 => 3,
        _ => 1,
    }
}

pub fn decode_midi_list(d: &[u8], initial_delta: bool) -> Result<Vec<Command>> {
    let (mut o, mut delta) = (0, 0);
    let mut out = Vec::new();
    let mut running: Option<u8> = None;
    if initial_delta {
        (delta, o) = read_delta(d, 0)?;
    }
    while o < d.len() {
        let first = d[o];
        let status = if first >= 0x80 {
            o += 1;
            match first {
                0x80..=0xef => running = Some(first),
                0xf0..=0xf7 => running = None,
                _ => {}
            }
            first
        } else {
            match running {
                Some(s) => s,
                None => return err("running-status data has no preceding status"),
            }
        };
        if status == 0xf0 || status == 0xf7 {
            let start = o - 1;
            loop {
                let Some(&b) = d.get(o) else { return err("SysEx segment has no terminator") };
                o += 1;
                if matches!(b, 0xf0 | 0xf4 | 0xf7) {
                    break;
                }
                if b & 0x80 != 0 {
                    return err("SysEx data contains a status byte");
                }
            }
            out.push(Command { delta, data: d[start..o].to_vec() });
        } else {
            let end = o + command_length(status) - 1;
            if end > d.len() {
                return err("MIDI command is truncated");
            }
            if d[o..end].iter().any(|b| b & 0x80 != 0) {
                return err("MIDI command data contains a status byte");
            }
            let mut data = vec![status];
            data.extend_from_slice(&d[o..end]);
            o = end;
            out.push(Command { delta, data });
        }
        delta = 0;
        if o < d.len() {
            (delta, o) = read_delta(d, o)?;
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct Packet {
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub midi_list: Vec<u8>,
    pub journal: Option<Vec<u8>>,
    pub initial_delta: bool,
}

pub fn parse_packet(d: &[u8]) -> Result<Packet> {
    if d.len() < 12 {
        return err("RTP packet is shorter than its fixed header");
    }
    if d[0] >> 6 != 2 {
        return err("RTP version is not 2");
    }
    if d[1] & 0x7f != 0x61 {
        return err("unexpected RTP payload type");
    }
    let mut o = 12 + (d[0] & 0x0f) as usize * 4;
    if d.len() < o {
        return err("RTP CSRC list is truncated");
    }
    if d[0] & 0x10 != 0 {
        if d.len() < o + 4 {
            return err("RTP header extension is truncated");
        }
        o += 4 + be16(d, o + 2) as usize * 4;
        if d.len() < o {
            return err("RTP header extension body is truncated");
        }
    }
    let mut p = &d[o..];
    if d[0] & 0x20 != 0 {
        let Some(&pad) = p.last() else { return err("RTP padding flag has no padding octet") };
        if pad == 0 || pad as usize > p.len() {
            return err("invalid RTP padding length");
        }
        p = &p[..p.len() - pad as usize];
    }
    let Some(&h) = p.first() else { return err("RTP-MIDI payload is empty") };
    let (len, start) = if h & 0x80 != 0 {
        if p.len() < 2 {
            return err("long MIDI header is truncated");
        }
        (((h & 0x0f) as usize) << 8 | p[1] as usize, 2)
    } else {
        ((h & 0x0f) as usize, 1)
    };
    let end = start + len;
    if end > p.len() {
        return err("MIDI list exceeds RTP payload");
    }
    let has_journal = h & 0x40 != 0;
    if !has_journal && end != p.len() {
        return err("trailing bytes without a recovery journal");
    }
    let initial_delta = h & 0x20 != 0;
    // Malformed lists must not enter the reorder buffer.
    decode_midi_list(&p[start..end], initial_delta)?;
    Ok(Packet {
        sequence: be16(d, 2),
        timestamp: be32(d, 4),
        ssrc: be32(d, 8),
        midi_list: p[start..end].to_vec(),
        journal: has_journal.then(|| p[end..].to_vec()),
        initial_delta,
    })
}

const SYSEX_MAX: usize = 1 << 20;

/// Joins segmented SysEx (F0…F0, F7…F0, F7…F7; F4 cancels).
#[derive(Default)]
pub struct Sysex {
    pending: Option<Vec<u8>>,
}

impl Sysex {
    pub fn reset(&mut self) {
        self.pending = None;
    }
    pub fn consume(&mut self, seg: &[u8]) -> Result<Option<Vec<u8>>> {
        let (start, term) = (seg[0], seg[seg.len() - 1]);
        let body = &seg[1..seg.len() - 1];
        let mut buf = if start == 0xf0 {
            self.pending = None;
            vec![0xf0]
        } else {
            match self.pending.take() {
                Some(b) => b,
                None => return err("SysEx continuation has no preceding start"),
            }
        };
        buf.extend_from_slice(body);
        match term {
            0xf7 if start == 0xf0 || buf.len() <= SYSEX_MAX => {
                buf.push(0xf7);
                Ok(Some(buf))
            }
            0xf4 if start == 0xf0 || buf.len() <= SYSEX_MAX => Ok(None),
            _ if buf.len() > SYSEX_MAX => err("SysEx is too long"),
            _ => {
                self.pending = Some(buf);
                Ok(None)
            }
        }
    }
}

#[derive(Default, Clone)]
pub struct Channel {
    program: Option<u8>,
    bank_msb: Option<u8>,
    bank_lsb: Option<u8>,
    controllers: HashMap<u8, u8>,
    pitch: Option<(u8, u8)>,
    pressure: Option<u8>,
    poly: HashMap<u8, u8>,
    /// Number of note-ons waiting for a note-off.
    notes: BTreeMap<u8, u32>,
}

/// What the receiver believes the instrument's channels hold.
#[derive(Default, Clone)]
pub struct MidiState {
    ch: [Channel; 16],
}

impl MidiState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn apply(&mut self, m: &[u8]) {
        if m.len() < 2 || !(0x80..=0xef).contains(&m[0]) {
            return;
        }
        let c = &mut self.ch[(m[0] & 0x0f) as usize];
        let (a, b) = (m[1] & 0x7f, m.get(2).copied().unwrap_or(0) & 0x7f);
        match m[0] & 0xf0 {
            0x90 if b > 0 => *c.notes.entry(a).or_insert(0) += 1,
            0x80 | 0x90 => {
                if let Some(n) = c.notes.get_mut(&a) {
                    *n -= 1;
                    if *n == 0 {
                        c.notes.remove(&a);
                    }
                }
            }
            0xa0 => {
                c.poly.insert(a, b);
            }
            0xb0 => {
                c.controllers.insert(a, b);
                match a {
                    0 => c.bank_msb = Some(b),
                    32 => c.bank_lsb = Some(b),
                    120 | 123..=127 => c.notes.clear(),
                    121 => {
                        c.pitch = Some((0, 64));
                        c.pressure = Some(0);
                        c.poly.clear();
                    }
                    _ => {}
                }
            }
            0xc0 => c.program = Some(a),
            0xd0 => c.pressure = Some(a),
            _ => c.pitch = Some((a, b)),
        }
    }

    /// Messages that silence every sounding note: note-offs, then releases of held pedals.
    pub fn silence(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (i, c) in self.ch.iter().enumerate() {
            let i = i as u8;
            for (&note, &n) in &c.notes {
                for _ in 0..n {
                    out.push(vec![0x80 | i, note, 64]);
                }
            }
            for pedal in [64, 66] {
                if c.controllers.get(&pedal).is_some_and(|v| *v >= 64) {
                    out.push(vec![0xb0 | i, pedal, 0]);
                }
            }
        }
        out
    }
}

struct ChannelJournal<'a> {
    channel: u8,
    p: Option<&'a [u8]>,
    c: Option<&'a [u8]>,
    w: Option<&'a [u8]>,
    n: Option<&'a [u8]>,
    t: Option<&'a [u8]>,
    a: Option<&'a [u8]>,
}

pub struct Journal<'a> {
    pub checkpoint: u16,
    channels: Vec<ChannelJournal<'a>>,
}

fn cut<'a>(d: &'a [u8], o: &mut usize, len: usize) -> Result<&'a [u8]> {
    if *o + len > d.len() {
        return err("journal chapter is truncated");
    }
    let s = &d[*o..*o + len];
    *o += len;
    Ok(s)
}

fn counted<'a>(d: &'a [u8], o: &mut usize) -> Result<&'a [u8]> {
    let Some(&b) = d.get(*o) else { return err("journal chapter is truncated") };
    cut(d, o, 1 + ((b & 0x7f) as usize + 1) * 2)
}

/// (number of note logs, number of OFFBITS octets, low, high)
fn note_header(c: &[u8]) -> (usize, usize, u8, u8) {
    let (low, high) = (c[1] >> 4, c[1] & 0x0f);
    let count = (c[0] & 0x7f) as usize;
    let count = if count == 127 && (low, high) == (15, 0) { 128 } else { count };
    let off = if low <= high { (high - low) as usize + 1 } else { 0 };
    (count, off, low, high)
}

fn parse_channel<'a>(d: &'a [u8], o: usize) -> Result<(ChannelJournal<'a>, usize)> {
    if o + 3 > d.len() {
        return err("channel journal header is truncated");
    }
    let len = ((d[o] & 3) as usize) << 8 | d[o + 1] as usize;
    if len < 3 || o + len > d.len() {
        return err("channel journal length is invalid");
    }
    let toc = d[o + 2];
    let b = &d[o..o + len];
    let mut k = 3;
    let mut j = ChannelJournal { channel: d[o] >> 3 & 0x0f, p: None, c: None, w: None, n: None, t: None, a: None };
    // The table of contents is in the order P C M W N E T A. M and E are skipped, not replayed.
    if toc & 0x80 != 0 {
        j.p = Some(cut(b, &mut k, 3)?);
    }
    if toc & 0x40 != 0 {
        j.c = Some(counted(b, &mut k)?);
    }
    if toc & 0x20 != 0 {
        if k + 2 > b.len() {
            return err("journal chapter length is truncated");
        }
        let l = ((b[k] & 3) as usize) << 8 | b[k + 1] as usize;
        if l < 2 {
            return err("journal chapter length is invalid");
        }
        cut(b, &mut k, l)?;
    }
    if toc & 0x10 != 0 {
        j.w = Some(cut(b, &mut k, 2)?);
    }
    if toc & 0x08 != 0 {
        if k + 2 > b.len() {
            return err("Chapter N header is truncated");
        }
        let (count, off, low, high) = note_header(&b[k..]);
        j.n = Some(cut(b, &mut k, 2 + count * 2 + off)?);
        if low > high && !matches!((low, high), (15, 0) | (15, 1)) {
            return err("Chapter N has an invalid OFFBITS range");
        }
    }
    if toc & 0x04 != 0 {
        counted(b, &mut k)?;
    }
    if toc & 0x02 != 0 {
        j.t = Some(cut(b, &mut k, 1)?);
    }
    if toc & 0x01 != 0 {
        j.a = Some(counted(b, &mut k)?);
    }
    Ok((j, o + len))
}

pub fn parse_journal(d: &[u8]) -> Result<Journal<'_>> {
    if d.len() < 3 {
        return err("recovery journal header is truncated");
    }
    let mut o = 3;
    if d[0] & 0x40 != 0 {
        // System journal: checked for length, not replayed.
        if o + 2 > d.len() {
            return err("system journal header is truncated");
        }
        let len = ((d[o] & 3) as usize) << 8 | d[o + 1] as usize;
        if len < 2 || o + len > d.len() {
            return err("system journal length is invalid");
        }
        o += len;
    }
    let mut channels: Vec<ChannelJournal> = Vec::new();
    if d[0] & 0x20 != 0 {
        for _ in 0..=(d[0] & 0x0f) {
            let (c, next) = parse_channel(d, o)?;
            o = next;
            channels.push(c);
        }
        if channels.windows(2).any(|w| w[0].channel > w[1].channel) {
            return err("channel journals are not in ascending order");
        }
    }
    if o != d.len() {
        return err("recovery journal has trailing bytes");
    }
    Ok(Journal { checkpoint: be16(d, 1), channels })
}

impl Journal<'_> {
    /// Returns the messages that bring `state` to what the journal describes.
    pub fn recover(&self, state: &mut MidiState) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for j in &self.channels {
            let n = j.channel;
            let s = &mut state.ch[n as usize];
            if let Some(c) = j.p {
                let (program, msb, lsb) = (c[0] & 0x7f, c[1] & 0x7f, c[2] & 0x7f);
                if c[1] & 0x80 != 0 {
                    if s.bank_msb != Some(msb) {
                        out.push(vec![0xb0 | n, 0, msb]);
                        s.bank_msb = Some(msb);
                        s.controllers.insert(0, msb);
                    }
                    if s.bank_lsb != Some(lsb) {
                        out.push(vec![0xb0 | n, 32, lsb]);
                        s.bank_lsb = Some(lsb);
                        s.controllers.insert(32, lsb);
                    }
                }
                if s.program != Some(program) {
                    out.push(vec![0xc0 | n, program]);
                    s.program = Some(program);
                }
            }
            for l in j.c.map(|c| &c[1..]).unwrap_or(&[]).chunks(2) {
                if l[1] & 0x80 != 0 {
                    continue; // toggle/count form: the value is not known
                }
                let ctl = l[0] & 0x7f;
                if s.controllers.insert(ctl, l[1]) != Some(l[1]) {
                    out.push(vec![0xb0 | n, ctl, l[1]]);
                }
                match ctl {
                    0 => s.bank_msb = Some(l[1]),
                    32 => s.bank_lsb = Some(l[1]),
                    _ => {}
                }
            }
            if let Some(c) = j.w {
                let p = (c[0] & 0x7f, c[1] & 0x7f);
                if s.pitch != Some(p) {
                    out.push(vec![0xe0 | n, p.0, p.1]);
                }
                s.pitch = Some(p);
            }
            if let Some(c) = j.n {
                let (count, _, low, _) = note_header(c);
                let (logs, off) = c[2..].split_at(count * 2);
                for l in logs.chunks(2) {
                    let note = l[0] & 0x7f;
                    if let std::collections::btree_map::Entry::Vacant(e) = s.notes.entry(note) {
                        if l[1] & 0x80 != 0 {
                            out.push(vec![0x90 | n, note, l[1] & 0x7f]);
                        }
                        e.insert(1);
                    }
                }
                for (i, bits) in off.iter().enumerate() {
                    for bit in 0..8 {
                        let note = (low as usize + i) * 8 + bit;
                        if bits & (0x80 >> bit) != 0 && s.notes.remove(&(note as u8)).is_some() {
                            out.push(vec![0x80 | n, note as u8, 64]);
                        }
                    }
                }
            }
            if let Some(c) = j.t {
                let v = c[0] & 0x7f;
                if s.pressure != Some(v) {
                    out.push(vec![0xd0 | n, v]);
                }
                s.pressure = Some(v);
            }
            for l in j.a.map(|c| &c[1..]).unwrap_or(&[]).chunks(2) {
                let (note, v) = (l[0] & 0x7f, l[1] & 0x7f);
                if s.poly.insert(note, v) != Some(v) {
                    out.push(vec![0xa0 | n, note, v]);
                }
            }
        }
        out
    }
}
