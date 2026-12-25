// SPDX-License-Identifier: MIT
//! USB MIDI outputs through the kernel's raw MIDI devices. No ALSA library and no sequencer:
//! the Pomera kernel has no sequencer.
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

#[repr(C)]
struct Info {
    device: u32,
    subdevice: u32,
    stream: i32,
    card: i32,
    flags: u32,
    id: [u8; 64],
    name: [u8; 80],
    subname: [u8; 32],
    subdevices_count: u32,
    subdevices_avail: u32,
    reserved: [u8; 64],
}

const fn ioc(dir: u32, kind: u8, nr: u32, size: usize) -> u32 {
    dir << 30 | (size as u32) << 16 | (kind as u32) << 8 | nr
}
const NEXT_DEVICE: u32 = ioc(3, b'U', 0x40, 4);
const RAWMIDI_INFO: u32 = ioc(3, b'U', 0x41, std::mem::size_of::<Info>());
const PREFER_SUBDEVICE: u32 = ioc(1, b'U', 0x42, 4);
const OPENED_INFO: u32 = ioc(2, b'W', 0x01, std::mem::size_of::<Info>());

fn ioctl<T>(f: &File, request: u32, arg: &mut T) -> io::Result<()> {
    // SAFETY: each request above is defined by the kernel to use an argument of T's size.
    match unsafe { libc::ioctl(f.as_raw_fd(), request as _, arg as *mut T) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

fn info() -> Info {
    // SAFETY: Info is plain integers.
    unsafe { std::mem::zeroed() }
}

fn text(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b.split(|c| *c == 0).next().unwrap_or(&[]));
    // The kernel cuts long names at a byte, which can split a Japanese character.
    s.chars().filter(|c| !c.is_control() && *c != '\u{fffd}').collect::<String>().trim().to_string()
}

fn output_name(port: &str, device: &str, number: u32, count: u32) -> String {
    match (port, device) {
        ("", d) => {
            let d = if d.is_empty() { "USB MIDI" } else { d };
            if count > 1 { format!("{d} {}", number + 1) } else { d.into() }
        }
        (p, _) => p.into(),
    }
}

/// `base` shortened to `max` bytes, with a number when that name is taken.
pub fn unique(base: &str, max: usize, taken: impl Fn(&str) -> bool) -> String {
    let cut = |max: usize| {
        let mut s = base.to_string();
        while s.len() > max {
            s.pop();
        }
        s.trim_end().to_string()
    };
    let numbered = (2..).map(|n| format!(" ({n})")).map(|e| cut(max - e.len()) + &e);
    std::iter::once(cut(max)).chain(numbered).find(|n| !taken(n)).unwrap()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    /// Unique among the connected outputs, and the same every time the device is plugged in.
    pub name: String,
    card: i32,
    device: u32,
    subdevice: u32,
}

/// Names of the sound control devices. It changes when a USB device comes or goes.
pub fn cards() -> Vec<i32> {
    let mut v: Vec<i32> = std::fs::read_dir("/dev/snd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("controlC")?.parse().ok())
        .collect();
    v.sort();
    v
}

pub fn scan() -> Vec<Output> {
    let mut out: Vec<Output> = Vec::new();
    for card in cards() {
        let Ok(ctl) = File::open(format!("/dev/snd/controlC{card}")) else { continue };
        let mut device = -1i32;
        while ioctl(&ctl, NEXT_DEVICE, &mut device).is_ok() && device >= 0 {
            let (mut sub, mut count) = (0, 1);
            while sub < count {
                let mut i = info();
                i.device = device as u32;
                i.subdevice = sub;
                i.stream = 0; // output
                if ioctl(&ctl, RAWMIDI_INFO, &mut i).is_err() {
                    break;
                }
                count = i.subdevices_count;
                let base = output_name(&text(&i.subname), &text(&i.name), sub, count);
                let name = unique(&base, 50, |n| out.iter().any(|o| o.name == n));
                out.push(Output { name, card, device: device as u32, subdevice: sub });
                sub += 1;
            }
        }
    }
    out
}

pub struct Port {
    file: Option<File>,
    pending: VecDeque<u8>,
    stuck_since: Option<i64>,
}

impl Port {
    pub fn open(o: &Output) -> io::Result<Port> {
        // The preference is remembered while the control device stays open.
        let ctl = File::open(format!("/dev/snd/controlC{}", o.card))?;
        let mut sub = o.subdevice as i32;
        ioctl(&ctl, PREFER_SUBDEVICE, &mut sub)?;
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/dev/snd/midiC{}D{}", o.card, o.device))?;
        let mut i = info();
        i.stream = 0;
        ioctl(&file, OPENED_INFO, &mut i)?;
        if i.subdevice != o.subdevice {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        Ok(Port { file: Some(file), pending: VecDeque::new(), stuck_since: None })
    }

    pub fn send(&mut self, data: &[u8], now: i64) -> io::Result<()> {
        self.pending.extend(data);
        self.flush(now)
    }

    pub fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Never blocks. Fails when the device is gone or has accepted nothing for two seconds.
    pub fn flush(&mut self, now: i64) -> io::Result<()> {
        let Some(f) = self.file.as_mut() else { return Ok(()) };
        while !self.pending.is_empty() {
            match f.write(self.pending.make_contiguous()) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.pending.drain(..n);
                    self.stuck_since = None;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let since = *self.stuck_since.get_or_insert(now);
                    if now - since > 20_000 || self.pending.len() > 1 << 20 {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // Closing waits until the device has sent its buffer, up to ten seconds when it hangs.
        if let Some(f) = self.file.take() {
            std::thread::spawn(move || drop(f));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(output_name("MU2000 MIDI 1", "MU2000", 0, 8), "MU2000 MIDI 1");
        assert_eq!(output_name("", "Synth", 1, 2), "Synth 2");
        assert_eq!(output_name("", "", 0, 1), "USB MIDI");
        assert_eq!(text("電子ピアノ\0rest".as_bytes()), "電子ピアノ");
        assert_eq!(text(&"電子ピアノ".as_bytes()[..13]), "電子ピア");
        let taken = ["Piano", "Piano (2)"];
        assert_eq!(unique("Piano", 50, |n| taken.contains(&n)), "Piano (3)");
        let long = "あ".repeat(30);
        let a = unique(&long, 50, |_| false);
        let b = unique(&long, 50, |n| n == a);
        assert!(a.len() <= 50 && b.len() <= 50 && a != b && b.ends_with(" (2)"));
    }

    #[test]
    fn kernel_layout() {
        assert_eq!(std::mem::size_of::<super::Info>(), 268);
    }
}
