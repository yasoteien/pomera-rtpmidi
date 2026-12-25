// SPDX-License-Identifier: MIT
//! Reads a script of datagrams and prints what the engine does. tests/compare.py uses it.
//! Input:  `<tick> <endpoint> <c|d> <a.b.c.d> <port> <hex>` or `<tick>` alone.
use pomera_rtpmidi::engine::*;
use std::io::{BufRead, Write};

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn main() {
    let original = std::env::args().nth(1).as_deref() == Some("original");
    let mut n = 0x1000_0000u32;
    let random = move || {
        n += 1;
        n
    };
    let mut e = Engine::new(Options { original, ..Default::default() }, Box::new(random));
    for i in 1..=4 {
        e.add_endpoint(i, &format!("test MIDI {i}"));
    }
    let mut w = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let f: Vec<&str> = line.split(' ').collect();
        let now: i64 = f[0].parse().unwrap();
        let mut out = Vec::new();
        e.tick(now, &mut out);
        if f.len() > 1 {
            let d: Vec<u8> = (0..f[5].len() / 2).map(|i| u8::from_str_radix(&f[5][i * 2..i * 2 + 2], 16).unwrap()).collect();
            let from = format!("{}:{}", f[3], f[4]).parse().unwrap();
            let sock = if f[2] == "c" { Sock::Control } else { Sock::Data };
            e.datagram(f[1].parse().unwrap(), sock, &d, from, now, &mut out);
        }
        for a in out {
            match a {
                Action::Send { ep, sock, to, data } => {
                    writeln!(w, "{now} S {ep} {} {to} {}", if sock == Sock::Control { "c" } else { "d" }, hex(&data)).unwrap()
                }
                Action::Write { ep, data } => writeln!(w, "{now} W {ep} {}", hex(&data)).unwrap(),
                Action::Release { ep } => writeln!(w, "{now} R {ep}").unwrap(),
                Action::Log(_) => {}
            }
        }
    }
}
