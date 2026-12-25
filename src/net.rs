// SPDX-License-Identifier: MIT
//! Which network the Pomera is on, and whether the user allowed it with `on`.
use std::ffi::CStr;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Command;
use std::time::Duration;

pub const ALLOWED: &str = "/etc/pomera-rtpmidi/networks";

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub interface: String,
    pub address: Ipv4Addr,
    pub mask: Ipv4Addr,
    /// NetworkManager's connection.
    pub uuid: String,
    pub name: String,
    pub wifi: bool,
}

impl Link {
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let m = u32::from(self.mask);
        u32::from(ip) & m == u32::from(self.address) & m
    }

    /// The router's MAC address. A wired connection has the same UUID everywhere, so it alone
    /// does not tell one place from another.
    pub fn router(&self) -> Option<String> {
        let routes = std::fs::read_to_string("/proc/net/route").ok()?;
        let gw = routes.lines().find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 2 && f[0] == self.interface && f[1] == "00000000")
                .then(|| u32::from_str_radix(f[2], 16).ok())
                .flatten()
        })?;
        let gw = Ipv4Addr::from(gw.to_ne_bytes()).to_string();
        for _ in 0..5 {
            let arp = std::fs::read_to_string("/proc/net/arp").ok()?;
            for l in arp.lines() {
                let f: Vec<&str> = l.split_whitespace().collect();
                if f.len() > 5 && f[0] == gw && f[5] == self.interface && f[3] != "00:00:00:00:00:00" {
                    return Some(f[3].to_string());
                }
            }
            // Any packet makes the kernel ask for the address.
            let _ = UdpSocket::bind((self.address, 0)).and_then(|s| s.send_to(&[0], (gw.as_str(), 9)));
            std::thread::sleep(Duration::from_millis(200));
        }
        None
    }
}

/// (interface, address, mask) of every IPv4 address that is up.
pub fn addresses() -> Vec<(String, Ipv4Addr, Ipv4Addr)> {
    let mut v = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: the list is only read between getifaddrs and freeifaddrs, and each address is
    // checked to be AF_INET before it is read as sockaddr_in.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return v;
        }
        let mut p = list;
        while let Some(i) = p.as_ref() {
            p = i.ifa_next;
            if i.ifa_addr.is_null() || i.ifa_netmask.is_null() || i.ifa_flags & libc::IFF_UP as u32 == 0 {
                continue;
            }
            if (*i.ifa_addr).sa_family as i32 == libc::AF_INET {
                let ip = |a: *mut libc::sockaddr| {
                    Ipv4Addr::from((*(a as *const libc::sockaddr_in)).sin_addr.s_addr.to_ne_bytes())
                };
                let name = CStr::from_ptr(i.ifa_name).to_string_lossy().into_owned();
                v.push((name, ip(i.ifa_addr), ip(i.ifa_netmask)));
            }
        }
        libc::freeifaddrs(list);
    }
    v
}

fn split_terse(line: &str) -> Vec<String> {
    let (mut v, mut escaped) = (vec![String::new()], false);
    for c in line.chars() {
        match c {
            '\\' if !escaped => {
                escaped = true;
                continue;
            }
            ':' if !escaped => v.push(String::new()),
            _ => v.last_mut().unwrap().push(c),
        }
        escaped = false;
    }
    v
}

/// Wi-Fi and wired connections that are up now. VPN, tethering bridges etc. are left out.
pub fn links() -> Vec<Link> {
    let out = Command::new("nmcli")
        .args(["-t", "-f", "UUID,TYPE,DEVICE,NAME", "connection", "show", "--active"])
        .env("LC_ALL", "C.UTF-8")
        .output();
    let Ok(out) = out else { return Vec::new() };
    let addresses = addresses();
    let mut v = Vec::new();
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        let f = split_terse(l);
        if f.len() != 4 || !matches!(f[1].as_str(), "802-11-wireless" | "802-3-ethernet") {
            continue;
        }
        if let Some((interface, address, mask)) = addresses.iter().find(|a| a.0 == f[2]).cloned() {
            let name = f[3].chars().filter(|c| !c.is_control()).collect();
            v.push(Link { interface, address, mask, uuid: f[0].clone(), name, wifi: f[1].ends_with("wireless") });
        }
    }
    v
}

/// One line of the list: UUID, router (`-` for Wi-Fi), name, security.
pub fn entry(l: &Link) -> Option<String> {
    let router = if l.wifi { "-".into() } else { l.router()? };
    Some(format!("{}\t{router}\t{}\t{}", l.uuid, l.name, security(l)))
}

fn security(l: &Link) -> &'static str {
    if !l.wifi {
        return "wired";
    }
    let o = Command::new("nmcli").args(["-g", "802-11-wireless-security.key-mgmt", "connection", "show", &l.uuid]).output();
    if o.is_ok_and(|o| o.status.success() && o.stdout.trim_ascii().is_empty()) { "open" } else { "protected" }
}

/// `open`, `protected` or `wired`, as it was when the network was allowed.
pub fn known_security(l: &Link, list: &str) -> String {
    let find = |line: &str| {
        let f: Vec<&str> = line.split('\t').collect();
        (f.len() == 4 && f[0] == l.uuid).then(|| f[3].to_string())
    };
    list.lines().find_map(find).unwrap_or_else(|| if l.wifi { "protected" } else { "wired" }.into())
}

pub fn is_allowed(l: &Link, list: &str) -> bool {
    let mut router = None;
    list.lines().any(|line| {
        let f: Vec<&str> = line.split('\t').collect();
        f.len() == 4
            && f[0] == l.uuid
            && (l.wifi || router.get_or_insert_with(|| l.router()).as_deref() == Some(f[1]))
    })
}

/// Wakes up when an IPv4 address is added or removed.
pub struct Monitor(OwnedFd);

impl Monitor {
    pub fn new() -> std::io::Result<Monitor> {
        // SAFETY: plain socket calls; the descriptor is owned at once.
        unsafe {
            let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
            let fd = libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut a: libc::sockaddr_nl = std::mem::zeroed();
            a.nl_family = libc::AF_NETLINK as u16;
            a.nl_groups = libc::RTMGRP_IPV4_IFADDR as u32;
            let size = std::mem::size_of_val(&a) as u32;
            if libc::bind(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, size) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Monitor(fd))
        }
    }
    pub fn fd(&self) -> i32 {
        self.0.as_raw_fd()
    }
    /// Discards the waiting messages. An overrun counts as a change, which is what we want.
    pub fn drain(&self) {
        let mut b = [0u8; 8192];
        // SAFETY: b is valid for its length.
        while unsafe { libc::recv(self.fd(), b.as_mut_ptr() as *mut _, b.len(), 0) } > 0 {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terse_output() {
        assert_eq!(split_terse(r"u:802-11-wireless:wlan0:cafe\: 2\\F"), ["u", "802-11-wireless", "wlan0", r"cafe: 2\F"]);
    }

    #[test]
    fn allowed_networks() {
        let mut l = Link {
            interface: "wlan0".into(),
            address: "192.168.1.5".parse().unwrap(),
            mask: "255.255.255.0".parse().unwrap(),
            uuid: "home".into(),
            name: "Home".into(),
            wifi: true,
        };
        assert!(is_allowed(&l, "x\t-\tX\topen\nhome\t-\tHome\tprotected\n"));
        assert!(!is_allowed(&l, "cafe\t-\tHome\topen\n"));
        assert!(!is_allowed(&l, ""));
        assert!(l.contains("192.168.1.200".parse().unwrap()));
        assert!(!l.contains("192.168.2.1".parse().unwrap()));
        // The same wired profile behind another router is another place.
        l.wifi = false;
        l.interface = "no-such-interface".into();
        assert!(!is_allowed(&l, "home\t00:11:22:33:44:55\tHome\twired\n"));
    }
}
