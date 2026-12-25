// SPDX-License-Identifier: MIT
//! A small Bonjour (mDNS, RFC 6762/6763) responder for `_apple-midi._udp`. It listens only while
//! the receiver is on, so no avahi-daemon is needed. It can share the port with avahi-daemon.
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);
const SERVICE: [&[u8]; 3] = [b"_apple-midi", b"_udp", b"local"];
const META: [&[u8]; 4] = [b"_services", b"_dns-sd", b"_udp", b"local"];
const A: u16 = 1;
const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;
const ANY: u16 = 255;
const FLUSH: u16 = 0x8001;
/// Services per packet, to stay below the Ethernet frame size.
const PER_PACKET: usize = 6;

pub type Name = Vec<Vec<u8>>;

fn name(labels: &[&[u8]]) -> Name {
    labels.iter().map(|l| l.to_vec()).collect()
}
fn same(a: &Name, b: &Name) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn put_name(b: &mut Vec<u8>, n: &Name) {
    for l in n {
        b.push(l.len() as u8);
        b.extend_from_slice(l);
    }
    b.push(0);
}

fn get_name(d: &[u8], mut o: usize) -> Option<(Name, usize)> {
    let (mut n, mut end, mut jumps) = (Vec::new(), None, 0);
    loop {
        let len = *d.get(o)? as usize;
        match len {
            0 => return Some((n, end.unwrap_or(o + 1))),
            1..=63 => {
                n.push(d.get(o + 1..o + 1 + len)?.to_vec());
                o += 1 + len;
                if n.len() > 40 {
                    return None;
                }
            }
            0xc0.. => {
                end.get_or_insert(o + 2);
                o = (len & 0x3f) << 8 | *d.get(o + 1)? as usize;
                jumps += 1;
                if jumps > 10 {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

#[derive(Default, Debug)]
pub struct Message {
    id: u16,
    response: bool,
    questions: Vec<(Name, u16)>,
    /// (owner, target) of PTR records in the answers.
    pointers: Vec<(Name, Name)>,
}

pub fn parse(d: &[u8]) -> Option<Message> {
    let mut m = Message { id: u16_at(d, 0)?, response: u16_at(d, 2)? & 0x8000 != 0, ..Default::default() };
    let mut o = 12;
    for _ in 0..u16_at(d, 4)? {
        let (n, e) = get_name(d, o)?;
        m.questions.push((n, u16_at(d, e)?));
        o = e + 4;
    }
    for _ in 0..u16_at(d, 6)? {
        let Some((n, e)) = get_name(d, o) else { break };
        let (Some(kind), Some(len)) = (u16_at(d, e), u16_at(d, e + 8)) else { break };
        if kind == PTR {
            if let Some((t, _)) = get_name(d, e + 10) {
                m.pointers.push((n, t));
            }
        }
        o = e + 10 + len as usize;
    }
    Some(m)
}

struct Record {
    owner: Name,
    kind: u16,
    class: u16,
    ttl: u32,
    data: Vec<u8>,
}

fn build(id: u16, questions: &[(Name, u16)], answers: &[Record]) -> Vec<u8> {
    let mut b = Vec::new();
    let flags = if answers.is_empty() { 0 } else { 0x8400 };
    for n in [id, flags, questions.len() as u16, answers.len() as u16, 0, 0] {
        b.extend_from_slice(&n.to_be_bytes());
    }
    for (n, kind) in questions {
        put_name(&mut b, n);
        b.extend_from_slice(&kind.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes());
    }
    for r in answers {
        put_name(&mut b, &r.owner);
        b.extend_from_slice(&r.kind.to_be_bytes());
        b.extend_from_slice(&r.class.to_be_bytes());
        b.extend_from_slice(&r.ttl.to_be_bytes());
        b.extend_from_slice(&(r.data.len() as u16).to_be_bytes());
        b.extend_from_slice(&r.data);
    }
    b
}

pub struct Responder {
    socket: UdpSocket,
    address: Ipv4Addr,
    host: Name,
    services: Vec<(String, u16)>,
    announcements: u32,
    next: Option<Instant>,
}

fn open(address: Ipv4Addr) -> io::Result<UdpSocket> {
    // SAFETY: plain socket calls; the descriptor is owned at once.
    let socket = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let s = UdpSocket::from_raw_fd(fd);
        let one = 1i32;
        for option in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
            libc::setsockopt(fd, libc::SOL_SOCKET, option, &one as *const _ as *const _, 4);
        }
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as u16;
        a.sin_port = GROUP.port().to_be();
        // Bound to the group: only multicast packets arrive here.
        a.sin_addr.s_addr = u32::from_ne_bytes(GROUP.ip().octets());
        if libc::bind(fd, &a as *const _ as *const libc::sockaddr, std::mem::size_of_val(&a) as u32) != 0 {
            return Err(io::Error::last_os_error());
        }
        let own = u32::from_ne_bytes(address.octets());
        libc::setsockopt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, &own as *const _ as *const _, 4);
        s
    };
    socket.join_multicast_v4(GROUP.ip(), &address)?;
    socket.set_multicast_ttl_v4(255)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

impl Responder {
    pub fn new(address: Ipv4Addr) -> io::Result<Responder> {
        Ok(Responder { socket: open(address)?, address, host: Vec::new(), services: Vec::new(), announcements: 0, next: None })
    }

    pub fn fd(&self) -> i32 {
        self.socket.as_raw_fd()
    }

    /// Asks the network which prefix is free: `pomera`, or `pomera-2` when another machine
    /// already offers services that start with `pomera `. Waits 0.75 seconds.
    pub fn choose_prefix(&self, wanted: &str) -> String {
        let query = build(0, &[(name(&SERVICE), PTR)], &[]);
        let mut taken: Vec<Vec<u8>> = Vec::new();
        for _ in 0..3 {
            let _ = self.socket.send_to(&query, GROUP);
            let until = Instant::now() + Duration::from_millis(250);
            while Instant::now() < until {
                let mut b = [0u8; 9000];
                match self.socket.recv_from(&mut b) {
                    Ok((n, from)) if from.ip() != self.address => {
                        if let Some(m) = parse(&b[..n]).filter(|m| m.response) {
                            taken.extend(m.pointers.into_iter().filter(|p| same(&p.0, &name(&SERVICE))).filter_map(|p| p.1.into_iter().next()));
                        }
                    }
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }
        let free = |p: &str| !taken.iter().any(|t| t.to_ascii_lowercase().starts_with(format!("{p} ").to_ascii_lowercase().as_bytes()));
        if free(wanted) {
            return wanted.into();
        }
        let base = wanted.rsplit_once('-').filter(|(_, n)| n.parse::<u32>().is_ok()).map_or(wanted, |x| x.0);
        (2..100).map(|n| format!("{base}-{n}")).find(|p| free(p)).unwrap_or_else(|| wanted.into())
    }

    pub fn publish(&mut self, prefix: &str, services: Vec<(String, u16)>) {
        let gone: Vec<_> = self.services.iter().filter(|s| !services.contains(s)).cloned().collect();
        self.send(&gone, 0);
        self.host = vec![format!("{prefix}-rtpmidi").into_bytes(), b"local".to_vec()];
        self.services = services;
        self.announcements = 3;
        self.next = Some(Instant::now());
    }

    fn records(&self, services: &[(String, u16)], ttl: u32) -> Vec<Record> {
        let mut v = Vec::new();
        for (n, port) in services {
            let owner: Name = std::iter::once(n.as_bytes().to_vec()).chain(name(&SERVICE)).collect();
            let mut target = Vec::new();
            put_name(&mut target, &owner);
            v.push(Record { owner: name(&SERVICE), kind: PTR, class: 1, ttl: ttl.min(4500), data: target });
            let mut data = vec![0, 0, 0, 0];
            data.extend_from_slice(&port.to_be_bytes());
            put_name(&mut data, &self.host);
            v.push(Record { owner: owner.clone(), kind: SRV, class: FLUSH, ttl: ttl.min(120), data });
            v.push(Record { owner, kind: TXT, class: FLUSH, ttl: ttl.min(4500), data: vec![0] });
        }
        if ttl > 0 {
            v.push(self.host_record());
        }
        v
    }

    fn host_record(&self) -> Record {
        Record { owner: self.host.clone(), kind: A, class: FLUSH, ttl: 120, data: self.address.octets().to_vec() }
    }

    fn send(&self, services: &[(String, u16)], ttl: u32) {
        for s in services.chunks(PER_PACKET) {
            let _ = self.socket.send_to(&build(0, &[], &self.records(s, ttl)), GROUP);
        }
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.next
    }

    pub fn tick(&mut self) {
        if self.next.is_some_and(|t| t <= Instant::now()) {
            self.send(&self.services, u32::MAX);
            self.announcements = self.announcements.saturating_sub(1);
            self.next = (self.announcements > 0).then(|| Instant::now() + Duration::from_secs(1));
        }
    }

    fn answer(&self, m: &Message) -> Vec<Vec<Record>> {
        let mut out: Vec<Vec<Record>> = Vec::new();
        for (n, kind) in &m.questions {
            let is = |k: u16| *kind == k || *kind == ANY;
            if same(n, &name(&SERVICE)) && is(PTR) {
                let known = |s: &&(String, u16)| {
                    !m.pointers.iter().any(|p| p.1.first().is_some_and(|l| l.as_slice() == s.0.as_bytes()))
                };
                let wanted: Vec<_> = self.services.iter().filter(known).cloned().collect();
                out.extend(wanted.chunks(PER_PACKET).map(|c| self.records(c, u32::MAX)));
            } else if same(n, &name(&META)) && is(PTR) && !self.services.is_empty() {
                let mut data = Vec::new();
                put_name(&mut data, &name(&SERVICE));
                out.push(vec![Record { owner: name(&META), kind: PTR, class: 1, ttl: 4500, data }]);
            } else if same(n, &self.host) && is(A) {
                out.push(vec![self.host_record()]);
            } else if n.len() == 4 && same(&n[1..].to_vec(), &name(&SERVICE)) && (is(SRV) || is(TXT)) {
                if let Some(s) = self.services.iter().find(|s| s.0.as_bytes().eq_ignore_ascii_case(&n[0])) {
                    let mut r = self.records(std::slice::from_ref(s), u32::MAX);
                    r.retain(|r| is(r.kind) || r.kind == A);
                    out.push(r);
                }
            }
        }
        out
    }

    /// Answers the waiting questions. `local` tells whether an address is on our network.
    pub fn receive(&mut self, local: impl Fn(Ipv4Addr) -> bool) {
        let mut b = [0u8; 9000];
        for _ in 0..32 {
            let Ok((n, std::net::SocketAddr::V4(from))) = self.socket.recv_from(&mut b) else { return };
            if !local(*from.ip()) {
                continue;
            }
            let Some(m) = parse(&b[..n]).filter(|m| !m.response) else { continue };
            // A question from another port than 5353 expects a plain DNS answer sent back to it.
            let plain = from.port() != 5353;
            for mut r in self.answer(&m) {
                let d = if plain {
                    r.iter_mut().for_each(|r| {
                        r.class = 1;
                        r.ttl = r.ttl.min(10);
                    });
                    build(m.id, &m.questions, &r)
                } else {
                    build(0, &[], &r)
                };
                let _ = self.socket.send_to(&d, if plain { from } else { GROUP });
            }
        }
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.send(&self.services, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn responder() -> Responder {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let services = vec![("pomera A".to_string(), 5004), ("pomera B".to_string(), 5006)];
        let host = vec![b"pomera-rtpmidi".to_vec(), b"local".to_vec()];
        Responder { socket, address: Ipv4Addr::new(10, 0, 0, 2), host, services, announcements: 0, next: None }
    }

    #[test]
    fn answers_only_what_it_owns() {
        let r = responder();
        let ask = |n: Name, k| r.answer(&parse(&build(7, &[(n, k)], &[])).unwrap());
        let browse = ask(name(&[b"_Apple-MIDI", b"_udp", b"local"]), PTR);
        assert_eq!(browse.len(), 1);
        let m = parse(&build(0, &[], &browse[0])).unwrap();
        assert!(m.response);
        assert_eq!(m.pointers.len(), 2);
        assert_eq!(m.pointers[1].1[0], b"pomera B");
        assert_eq!(ask(name(&[b"pomera B", b"_apple-midi", b"_udp", b"local"]), SRV)[0][0].data[4..6], 5006u16.to_be_bytes());
        assert!(ask(name(&[b"_http", b"_tcp", b"local"]), PTR).is_empty());
        assert!(ask(name(&[b"pomera C", b"_apple-midi", b"_udp", b"local"]), SRV).is_empty());
    }

    #[test]
    fn skips_known_answers() {
        let r = responder();
        let known = r.records(&r.services[..1], 4500);
        let mut m = parse(&build(0, &[], &known)).unwrap();
        m.questions.push((name(&SERVICE), PTR));
        assert_eq!(r.answer(&m)[0][0].data[1..9], *b"pomera B");
    }

    #[test]
    fn survives_garbage() {
        let good = build(0, &[], &responder().records(&[("x".into(), 1)], 9));
        let mut n = 1u32;
        for _ in 0..20_000 {
            let mut d = good.clone();
            for _ in 0..3 {
                n = n.wrapping_mul(1664525).wrapping_add(1013904223);
                let i = (n >> 8) as usize % d.len();
                d[i] = (n >> 24) as u8;
            }
            d.truncate((n >> 5) as usize % (good.len() + 1));
            let _ = parse(&d);
        }
        assert!(parse(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 12, 0, 1, 0, 1]).is_none());
    }
}
