// SPDX-License-Identifier: MIT
//! The service: one loop around the engine, the sockets, the MIDI outputs and Bonjour.
use crate::engine::{Action, Engine, Options, Sock, TICKS_PER_SEC};
use crate::mdns::Responder;
use crate::net::{self, Link, Monitor};
use crate::rawmidi::{self, Output, Port};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

pub const STATUS: &str = "/run/pomera-rtpmidi/status";
const FIRST_PORT: u16 = 5004;
const LAST_PORT: u16 = 5130;

static STOP: AtomicBool = AtomicBool::new(false);
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: i32) {
    STOP.store(true, Ordering::Relaxed);
    wake();
}
fn wake() {
    // SAFETY: write is allowed in signal handlers, and the descriptor stays open until exit.
    unsafe { libc::write(WAKE.load(Ordering::Relaxed), b"x".as_ptr() as *const _, 1) };
}

/// Time in ticks of 100 microseconds.
fn now() -> i64 {
    // SAFETY: clock_gettime fills the structure it is given.
    let t = unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t);
        t
    };
    t.tv_sec as i64 * TICKS_PER_SEC + t.tv_nsec as i64 / 100_000
}

/// Remembers the name prefix and the UDP port of every output, so that a sender finds the
/// same services again after a restart.
struct Memory {
    path: PathBuf,
    prefix: Option<String>,
    ports: BTreeMap<String, u16>,
}

impl Memory {
    fn load(path: PathBuf) -> Memory {
        let mut m = Memory { path, prefix: None, ports: BTreeMap::new() };
        for l in std::fs::read_to_string(&m.path).unwrap_or_default().lines() {
            match l.split_once('\t') {
                Some(("prefix", p)) => m.prefix = Some(p.into()),
                Some((port, name)) => {
                    if let Ok(p) = port.parse() {
                        m.ports.insert(name.into(), p);
                    }
                }
                None => {}
            }
        }
        m
    }
    fn save(&self) {
        let mut s = format!("prefix\t{}\n", self.prefix.as_deref().unwrap_or(""));
        for (name, port) in &self.ports {
            s += &format!("{port}\t{name}\n");
        }
        if let Err(e) = write_whole(&self.path, &s) {
            eprintln!("cannot save {}: {e}", self.path.display());
        }
    }
    fn candidates(&self, output: &str) -> Vec<u16> {
        let used: HashSet<u16> = self.ports.values().copied().collect();
        let free = (FIRST_PORT..=LAST_PORT).step_by(2).filter(|p| !used.contains(p));
        self.ports.get(output).copied().into_iter().chain(free).collect()
    }
}

pub fn write_whole(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

struct Endpoint {
    output: Output,
    service: String,
    control: UdpSocket,
    data: UdpSocket,
    present: bool,
    port: Option<Port>,
    /// Close the output at this time unless a new session uses it.
    close_at: Option<i64>,
    retry_at: i64,
    problem: Option<String>,
}

struct Online {
    link: Link,
    responder: Option<Responder>,
    prefix: String,
    endpoints: BTreeMap<u32, Endpoint>,
}

enum Verdict {
    Allowed(Link),
    Blocked(String),
    Offline,
}

struct Daemon {
    engine: Engine,
    memory: Memory,
    online: Option<Online>,
    /// The address is gone or not yet checked: accept nothing.
    paused: bool,
    offline_since: Option<i64>,
    /// An output could not get its ports; try again.
    incomplete: bool,
    verdict: Verdict,
    next_id: u32,
    cards: Vec<i32>,
    last_status: String,
    /// Something the status shows may have changed.
    changed: bool,
    buffer: Vec<u8>,
    last_log: String,
    log_until: i64,
    log_lines: u32,
    status_at: i64,
    status_path: PathBuf,
}

pub struct Settings {
    pub prefix: String,
    pub status: PathBuf,
    pub state: PathBuf,
    /// Testing: use this address without asking NetworkManager.
    pub address: Option<std::net::Ipv4Addr>,
}

fn check(address: Option<std::net::Ipv4Addr>) -> Verdict {
    if let Some(a) = address {
        let found = net::addresses().into_iter().find(|x| x.1 == a);
        return found.map_or(Verdict::Offline, |(interface, address, mask)| {
            Verdict::Allowed(Link { interface, address, mask, uuid: String::new(), name: "test".into(), wifi: true })
        });
    }
    let links = net::links();
    let list = std::fs::read_to_string(net::ALLOWED).unwrap_or_default();
    match links.iter().find(|l| net::is_allowed(l, &list)) {
        Some(l) => Verdict::Allowed(l.clone()),
        None => links.into_iter().next().map_or(Verdict::Offline, |l| Verdict::Blocked(l.name)),
    }
}

fn bind(link: &Link, port: u16) -> io::Result<UdpSocket> {
    let s = UdpSocket::bind((link.address, port))?;
    s.set_nonblocking(true)?;
    Ok(s)
}

impl Daemon {
    fn go_offline(&mut self, why: &str) {
        let mut out = Vec::new();
        self.engine.end_all(why, now(), &mut out);
        self.act(out);
        let mut gone = Vec::new();
        for ep in self.online.take().into_iter().flat_map(|o| o.endpoints.into_keys()) {
            self.engine.remove_endpoint(ep, now(), &mut gone);
        }
    }

    fn apply(&mut self, v: Verdict) {
        self.paused = false;
        self.changed = true;
        match &v {
            Verdict::Allowed(l) => {
                if self.online.as_ref().is_some_and(|o| o.link != *l) {
                    self.go_offline("the network changed");
                }
                if self.online.is_none() {
                    eprintln!("on: {} ({})", l.name, l.interface);
                    let responder = Responder::new(l.address).map_err(|e| eprintln!("Bonjour is not available: {e}")).ok();
                    let wanted = self.memory.prefix.clone().unwrap();
                    let prefix = responder.as_ref().map_or(wanted.clone(), |r| r.choose_prefix(&wanted));
                    if prefix != wanted {
                        self.memory.prefix = Some(prefix.clone());
                        self.memory.save();
                    }
                    self.online = Some(Online { link: l.clone(), responder, prefix, endpoints: BTreeMap::new() });
                    self.rescan();
                }
            }
            Verdict::Blocked(name) => {
                if self.online.is_some() || !matches!(&self.verdict, Verdict::Blocked(n) if n == name) {
                    eprintln!("waiting: {name} is not an allowed network; all ports are closed");
                }
                self.go_offline("another network");
            }
            Verdict::Offline => self.go_offline("no network"),
        }
        self.verdict = v;
    }

    fn rescan(&mut self) {
        self.cards = rawmidi::cards();
        self.incomplete = false;
        self.changed = true;
        let Some(o) = self.online.as_mut() else { return };
        let outputs = rawmidi::scan();
        let mut out = Vec::new();
        let mut changed = o.endpoints.is_empty();
        // An output that is gone keeps its session: a loose cable often comes back.
        o.endpoints.retain(|&ep, e| {
            let found = outputs.iter().find(|x| x.name == e.output.name);
            if found != Some(&e.output) {
                e.port = None;
                self.engine.output_lost(ep);
            }
            if let Some(f) = found {
                e.output = f.clone();
            }
            e.present = found.is_some();
            let keep = e.present || self.engine.session(ep).is_some();
            if !keep {
                self.engine.remove_endpoint(ep, now(), &mut out);
                changed = true;
            }
            keep
        });
        for output in outputs {
            if o.endpoints.values().any(|e| e.output.name == output.name) {
                continue;
            }
            let pair = self.memory.candidates(&output.name).into_iter().find_map(|p| {
                Some((p, bind(&o.link, p).ok()?, bind(&o.link, p + 1).ok()?))
            });
            let Some((port, control, data)) = pair else {
                eprintln!("no free UDP port for {}", output.name);
                self.incomplete = true;
                continue;
            };
            if self.memory.ports.insert(output.name.clone(), port) != Some(port) {
                self.memory.save();
            }
            // A Bonjour name holds at most 63 bytes; rmp-jukebox needs four of them for itself.
            let full = format!("{} {}", o.prefix, output.name);
            let service = rawmidi::unique(&full, 59, |n| o.endpoints.values().any(|e| e.service == n));
            eprintln!("listening: {service} (UDP {port}, {})", port + 1);
            self.next_id += 1;
            self.engine.add_endpoint(self.next_id, &service);
            let e = Endpoint { output, service, control, data, present: true, port: None, close_at: None, retry_at: 0, problem: None };
            o.endpoints.insert(self.next_id, e);
            changed = true;
        }
        if let (true, Some(r)) = (changed, o.responder.as_mut()) {
            let list = o.endpoints.values().map(|e| (e.service.clone(), e.control.local_addr().map_or(0, |a| a.port())));
            r.publish(&o.prefix, list.collect());
        }
        self.act(out);
    }

    fn act(&mut self, actions: Vec<Action>) {
        let t = now();
        for a in actions {
            // Connecting, disconnecting and errors all leave a log line or release the output.
            self.changed |= matches!(a, Action::Log(_) | Action::Release { .. });
            let Some(o) = self.online.as_mut() else { return };
            match a {
                Action::Log(s) => {
                    // The same trouble comes with every packet, and anyone on the network can cause
                    // log lines: at most 20 lines a minute, and no line twice in a row.
                    if t >= self.log_until {
                        (self.log_until, self.log_lines) = (t + 60 * TICKS_PER_SEC, 0);
                        self.last_log.clear();
                    }
                    if self.last_log != s && self.log_lines < 20 {
                        eprintln!("{s}");
                        self.log_lines += 1;
                        self.last_log = s;
                    }
                }
                Action::Send { ep, sock, to, data } => {
                    if let Some(e) = o.endpoints.get(&ep) {
                        let s = if sock == Sock::Control { &e.control } else { &e.data };
                        let _ = s.send_to(&data, to);
                    }
                }
                Action::Release { ep } => {
                    if let Some(e) = o.endpoints.get_mut(&ep) {
                        e.close_at = Some(t + TICKS_PER_SEC);
                        e.problem = None;
                    }
                }
                Action::Write { ep, data } => {
                    let Some(e) = o.endpoints.get_mut(&ep) else { continue };
                    e.close_at = None;
                    if e.port.is_none() {
                        if t < e.retry_at {
                            continue;
                        }
                        match Port::open(&e.output) {
                            Ok(p) => {
                                e.port = Some(p);
                                e.problem = None;
                                self.changed = true;
                            }
                            Err(x) => {
                                self.fail(ep, x);
                                continue;
                            }
                        }
                    }
                    let r = self.online.as_mut().and_then(|o| o.endpoints.get_mut(&ep)?.port.as_mut()?.send(&data, t).err());
                    if let Some(x) = r {
                        self.fail(ep, x);
                    }
                }
            }
        }
    }

    fn fail(&mut self, ep: u32, error: io::Error) {
        self.changed = true;
        self.engine.output_lost(ep);
        let Some(e) = self.online.as_mut().and_then(|o| o.endpoints.get_mut(&ep)) else { return };
        let busy = matches!(error.raw_os_error(), Some(libc::EBUSY | libc::EAGAIN));
        let text = if busy { "busy".to_string() } else { error.to_string() };
        if e.problem.as_ref() != Some(&text) {
            eprintln!("{}: {text}", e.output.name);
        }
        e.problem = Some(text);
        e.port = None;
        e.retry_at = now() + TICKS_PER_SEC / 4;
    }

    /// Takes an output back when the program that was using it has ended.
    fn reopen(&mut self) {
        let Some(o) = self.online.as_mut() else { return };
        for (&ep, e) in &mut o.endpoints {
            if e.present && e.problem.is_some() && e.port.is_none() && self.engine.session(ep).is_some() {
                if let Ok(p) = Port::open(&e.output) {
                    eprintln!("{}: available again", e.output.name);
                    e.port = Some(p);
                    e.problem = None;
                    self.changed = true;
                }
            }
        }
    }

    fn receive(&mut self, ep: u32, sock: Sock) {
        // Longer than any packet on Ethernet or Wi-Fi.
        let mut b = std::mem::take(&mut self.buffer);
        self.receive_into(ep, sock, &mut b);
        self.buffer = b;
    }

    fn receive_into(&mut self, ep: u32, sock: Sock, b: &mut [u8]) {
        for _ in 0..64 {
            let Some(o) = self.online.as_ref() else { return };
            let Some(e) = o.endpoints.get(&ep) else { return };
            let s = if sock == Sock::Control { &e.control } else { &e.data };
            let (n, from) = match s.recv_from(b) {
                Ok((n, SocketAddr::V4(from))) => (n, from),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                _ => continue, // an ICMP error of an earlier packet
            };
            if self.paused || !o.link.contains(*from.ip()) {
                continue;
            }
            let mut out = Vec::new();
            self.engine.datagram(ep, sock, &b[..n], SocketAddrV4::new(*from.ip(), from.port()), now(), &mut out);
            self.act(out);
        }
    }

    fn status(&mut self) {
        // At most ten times a second.
        if !self.changed || now() < self.status_at {
            return;
        }
        self.changed = false;
        self.status_at = now() + TICKS_PER_SEC / 10;
        let mut s = match &self.verdict {
            Verdict::Allowed(l) => {
                let list = std::fs::read_to_string(net::ALLOWED).unwrap_or_default();
                format!("network\t{}\t{}\t{}\t{}\n", l.name, l.interface, l.address, net::known_security(l, &list))
            },
            Verdict::Blocked(n) => format!("blocked\t{n}\t\t\t\n"),
            Verdict::Offline => "offline\n".into(),
        };
        for (&ep, e) in self.online.iter().flat_map(|o| &o.endpoints) {
            let port = e.control.local_addr().map_or(0, |a| a.port());
            let state = if !e.present { "absent" } else { e.problem.as_deref().unwrap_or("ok") };
            let peer = self.engine.session(ep).map_or("\t".into(), |p| format!("{}\t{}", p.peer_name, p.peer));
            s += &format!("output\t{}\t{port}\t{state}\t{peer}\n", e.service);
        }
        if s != self.last_status {
            if let Err(e) = write_whole(&self.status_path, &s) {
                eprintln!("cannot write the status: {e}");
            }
            self.last_status = s;
        }
    }
}

pub fn run(settings: Settings) -> io::Result<()> {
    let mut pipe = [0i32; 2];
    // SAFETY: pipe2 fills two descriptors; they stay open until exit.
    unsafe {
        if libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) != 0 {
            return Err(io::Error::last_os_error());
        }
        WAKE.store(pipe[1], Ordering::Relaxed);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
    }
    let monitor = Monitor::new()?;
    let mut memory = Memory::load(settings.state);
    memory.prefix = memory.prefix.filter(|p| *p == settings.prefix || p.strip_prefix(&settings.prefix).is_some_and(|r| r.starts_with('-'))).or(Some(settings.prefix));
    let random = || {
        let mut b = [0u8; 4];
        // SAFETY: getrandom fills b.
        unsafe { libc::getrandom(b.as_mut_ptr() as *mut _, 4, 0) };
        u32::from_ne_bytes(b)
    };
    let mut d = Daemon {
        engine: Engine::new(Options::default(), Box::new(random)),
        memory,
        online: None,
        paused: true,
        offline_since: None,
        incomplete: false,
        verdict: Verdict::Offline,
        next_id: 0,
        cards: rawmidi::cards(),
        last_status: String::new(),
        changed: true,
        buffer: vec![0; 4096],
        last_log: String::new(),
        log_until: 0,
        log_lines: 0,
        status_at: 0,
        status_path: settings.status,
    };
    let (sender, verdicts) = std::sync::mpsc::channel();
    // Asking NetworkManager takes a moment, so it is done beside the music.
    let start_check = |delay: u64| {
        let (sender, address) = (sender.clone(), settings.address);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay));
            let _ = sender.send(check(address));
            wake();
        });
    };
    start_check(0);
    let mut next_scan = now() + 2 * TICKS_PER_SEC;

    while !STOP.load(Ordering::Relaxed) {
        let t = now();
        let mut out = Vec::new();
        d.engine.tick(t, &mut out);
        d.act(out);
        if t >= next_scan {
            next_scan = t + 2 * TICKS_PER_SEC;
            d.reopen();
            let released = d.online.iter().flat_map(|o| &o.endpoints).any(|(&ep, e)| !e.present && d.engine.session(ep).is_none());
            if released || d.incomplete || rawmidi::cards() != d.cards {
                // The names of a new device may not be ready at once.
                std::thread::sleep(Duration::from_millis(50));
                d.rescan();
            }
        }
        let mut due = d.engine.next_due().unwrap_or(i64::MAX).min(next_scan);
        let mut failed = Vec::new();
        for (&ep, e) in d.online.iter_mut().flat_map(|o| o.endpoints.iter_mut()) {
            if let Some(p) = e.port.as_mut().filter(|p| p.waiting()) {
                match p.flush(t) {
                    Ok(()) if p.waiting() => due = due.min(t + 10),
                    Ok(()) => {}
                    Err(x) => failed.push((ep, x)),
                }
            }
            if let Some(c) = e.close_at {
                if c <= t {
                    e.port = None;
                    e.close_at = None;
                } else {
                    due = due.min(c);
                }
            }
        }
        failed.into_iter().for_each(|(ep, x)| d.fail(ep, x));
        if d.changed {
            due = due.min(d.status_at.max(t));
        }
        let mut wait = Duration::from_micros((due - now()).max(0) as u64 * 100);
        if let Some(r) = d.online.as_mut().and_then(|o| o.responder.as_mut()) {
            r.tick();
            if let Some(n) = r.next_due() {
                wait = wait.min(n.saturating_duration_since(std::time::Instant::now()));
            }
        }
        d.status();

        let mut fds = vec![pipe[0], monitor.fd()];
        let mut sources = Vec::new();
        if let Some(o) = &d.online {
            fds.push(o.responder.as_ref().map_or(-1, |r| r.fd()));
            for (&ep, e) in &o.endpoints {
                fds.extend([e.control.as_raw_fd(), e.data.as_raw_fd()]);
                sources.extend([(ep, Sock::Control), (ep, Sock::Data)]);
            }
        }
        let mut polls: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
        let spec = libc::timespec { tv_sec: wait.as_secs() as _, tv_nsec: wait.subsec_nanos() as _ };
        // SAFETY: polls is valid for its length, spec for the call.
        if unsafe { libc::ppoll(polls.as_mut_ptr(), polls.len() as _, &spec, std::ptr::null()) } <= 0 {
            continue;
        }
        let ready = |i: usize| polls.get(i).is_some_and(|p| p.revents != 0);
        if ready(0) {
            let mut b = [0u8; 64];
            // SAFETY: b is valid for its length.
            while unsafe { libc::read(pipe[0], b.as_mut_ptr() as *mut _, b.len()) } > 0 {}
        }
        if ready(1) {
            monitor.drain();
            // Same address: a lease was renewed. Otherwise accept nothing until it is checked.
            if let Some(o) = &d.online {
                d.paused |= !net::addresses().iter().any(|a| a.1 == o.link.address && a.0 == o.link.interface);
            }
            for delay in [0, 1000, 4000] {
                start_check(delay);
            }
        }
        while let Ok(v) = verdicts.try_recv() {
            // A short dropout keeps the sessions but accepts nothing until the network is back.
            if matches!(v, Verdict::Offline) && d.online.is_some() {
                d.paused = true;
                if t - *d.offline_since.get_or_insert(t) < 15 * TICKS_PER_SEC {
                    start_check(3000);
                    continue;
                }
            }
            d.offline_since = None;
            d.apply(v);
        }
        if ready(2) {
            if let Some(o) = d.online.as_mut() {
                let link = o.link.clone();
                if let Some(r) = o.responder.as_mut() {
                    r.receive(|ip| link.contains(ip));
                }
            }
        }
        for (i, (ep, sock)) in sources.into_iter().enumerate() {
            if ready(3 + i) {
                d.receive(ep, sock);
            }
        }
    }
    d.go_offline("the receiver is turned off");
    let _ = std::fs::remove_file(&d.status_path);
    // Let the closing threads finish sending the note-offs.
    std::thread::sleep(Duration::from_millis(200));
    Ok(())
}
