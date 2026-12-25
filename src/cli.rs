// SPDX-License-Identifier: MIT
//! `pomera-rtpmidi on | off | status`
use crate::{daemon, net};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const UNIT: &str = "pomera-rtpmidi.service";

fn japanese() -> bool {
    let v = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|k| std::env::var(k).ok()).find(|v| !v.is_empty());
    v.is_some_and(|v| v.starts_with("ja"))
}

macro_rules! say {
    ($ja:literal, $en:literal $(, $a:expr)*) => {
        if japanese() { println!($ja $(, $a)*) } else { println!($en $(, $a)*) }
    };
}

fn systemctl(args: &[&str]) -> bool {
    Command::new("systemctl").args(args).status().is_ok_and(|s| s.success())
}

fn active() -> bool {
    systemctl(&["is-active", "--quiet", UNIT])
}

/// Exit codes. Other programs rely on them.
const FAILED: i32 = 1;
const USAGE: i32 = 2;
const DENIED: i32 = 3;
const NO_NETWORK: i32 = 4;

fn root() -> bool {
    // SAFETY: geteuid has no conditions.
    unsafe { libc::geteuid() == 0 }
}

/// Runs `on` or `off` as root. polkit allows the person sitting at the Pomera to start these two
/// units without a password; anyone else goes through sudo, which needs a terminal.
fn elevate(verb: &str, plain: bool) -> i32 {
    let unit = format!("pomera-rtpmidi-{verb}.service");
    let r = Command::new("systemctl").args(["start", "--no-ask-password", &unit]).env("LC_ALL", "C").output();
    match r {
        Ok(o) if o.status.success() => return status(plain),
        Ok(o) => {
            let e = String::from_utf8_lossy(&o.stderr).to_lowercase();
            if !(e.contains("denied") || e.contains("authentication") || e.contains("not found")) {
                say_error("失敗しました。詳しくは journalctl -u を見てください: ", "It failed. See journalctl -u ", &unit);
                return FAILED;
            }
        }
        Err(_) => {}
    }
    use std::io::IsTerminal;
    if plain || !std::io::stdin().is_terminal() {
        say_error("管理者の権限が必要です: ", "Root rights are needed: ", &format!("sudo pomera-rtpmidi {verb}"));
        return DENIED;
    }
    let me = std::env::current_exe().unwrap_or_else(|_| "pomera-rtpmidi".into());
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|k| Some(format!("{k}={}", std::env::var(k).ok()?)));
    let s = Command::new("sudo").arg("env").args(locale).arg(me).arg(verb).status();
    s.ok().and_then(|s| s.code()).unwrap_or(FAILED)
}

fn say_error(ja: &str, en: &str, detail: &str) {
    eprintln!("{}{detail}", if japanese() { ja } else { en });
}

fn on(plain: bool) -> i32 {
    let links = net::links();
    if links.is_empty() {
        say_error(
            "ネットワークに接続されていません。Wi-Fi か有線 LAN に接続してから、もう一度実行してください。",
            "Not connected to a network. Connect to Wi-Fi or a wired network and try again.",
            "",
        );
        return NO_NETWORK;
    }
    if !root() {
        return elevate("on", plain);
    }
    let old = std::fs::read_to_string(net::ALLOWED).unwrap_or_default();
    let mut list = old.clone();
    for l in &links {
        if net::is_allowed(l, &list) {
            continue;
        }
        match net::entry(l) {
            Some(e) => list += &format!("{e}\n"),
            None => say_error("ルーターを判別できないため、許可しませんでした: ", "Not allowed, because its router did not answer: ", &l.name),
        }
    }
    let path = Path::new(net::ALLOWED);
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    if let Err(e) = daemon::write_whole(path, &list) {
        eprintln!("{}: {e}", net::ALLOWED);
        return FAILED;
    }
    if active() && list == old {
        return status(plain);
    }
    let _ = std::fs::remove_file(daemon::STATUS);
    if !systemctl(&["enable", "--quiet", UNIT]) || !systemctl(&["restart", UNIT]) {
        return FAILED;
    }
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if std::fs::read_to_string(daemon::STATUS).is_ok_and(|s| !s.starts_with("offline")) {
            break;
        }
    }
    status(plain)
}

fn off(plain: bool) -> i32 {
    if !root() {
        return elevate("off", plain);
    }
    if !systemctl(&["disable", "--now", "--quiet", UNIT]) {
        return FAILED;
    }
    let _ = std::fs::remove_file(net::ALLOWED);
    status(plain)
}

/// The state for other programs: tab-separated, the same in every language.
fn status_plain(running: bool, s: &str) {
    let state = match s.split(['\t', '\n']).next() {
        _ if !running => "off",
        Some("network") => "on",
        Some("blocked") => "paused-network",
        _ => "offline",
    };
    println!("state\t{state}");
    if !running {
        return;
    }
    for l in s.lines() {
        let mut f: Vec<&str> = l.split('\t').collect();
        match (f[0], f.len()) {
            ("network", 5) => println!("{l}"),
            ("blocked", 5) => println!("network\t{}\t\t\t", f[1]),
            ("output", 6) => {
                if !matches!(f[3], "ok" | "busy" | "absent") {
                    f[3] = "error";
                }
                println!("{}", f.join("\t"));
            }
            _ => {}
        }
    }
}

fn status(plain: bool) -> i32 {
    let running = active();
    let s = std::fs::read_to_string(daemon::STATUS).unwrap_or_default();
    if plain {
        status_plain(running, &s);
        return 0;
    }
    if !running {
        say!("RTP-MIDI の受信: 停止中（ポートは閉じています）", "RTP-MIDI: off (no open ports)");
        say!("開始する場合: pomera-rtpmidi on", "To turn it on: pomera-rtpmidi on");
        return 0;
    }
    let mut lines = s.lines().map(|l| l.split('\t').collect::<Vec<_>>());
    match lines.next().as_deref() {
        Some(["network", name, interface, address, security]) => {
            say!("RTP-MIDI の受信: 動作中", "RTP-MIDI: on");
            say!("ネットワーク: {}（{}、{}）", "Network: {} ({}, {})", name, interface, address);
            if *security == "open" {
                say!(
                    "注意: パスワードのない Wi-Fi です。同じ Wi-Fi にいる人は誰でも接続できます。停止する場合は pomera-rtpmidi off を実行してください。",
                    "Warning: this Wi-Fi has no password. Anyone on it can connect. To stop: pomera-rtpmidi off"
                );
            }
        }
        Some(["blocked", name, ..]) => {
            say!("RTP-MIDI の受信: 休止中（ポートは閉じています）", "RTP-MIDI: paused (no open ports)");
            say!("「{}」は、受信を許可していないネットワークです。", "\"{}\" is not an allowed network.", name);
            say!("このネットワークでも使う場合: pomera-rtpmidi on", "To use it here too: pomera-rtpmidi on");
            return 0;
        }
        _ => {
            say!("RTP-MIDI の受信: 休止中（ネットワークに接続されていません）", "RTP-MIDI: paused (not connected to a network)");
            return 0;
        }
    }
    let outputs: Vec<_> = lines.filter(|f| f.len() == 6 && f[0] == "output").collect();
    if outputs.is_empty() {
        say!("MIDI 出力: なし（USB の MIDI 機器をつなぐと、自動で追加されます）", "MIDI outputs: none (plug in a USB MIDI device; it is added by itself)");
        return 0;
    }
    say!("接続先の一覧:", "Destinations:");
    for f in outputs {
        let port: u32 = f[2].parse().unwrap_or(0);
        println!("  {}  (UDP {port}, {})", f[1], port + 1);
        match f[3] {
            "ok" => {}
            "absent" => say!("    機器が外れています", "    the device is unplugged"),
            "busy" => say!("    ほかのアプリがこの出力を使用中です", "    another program is using this output"),
            e => say!("    出力できません: {}", "    cannot play: {}", e),
        }
        if f[4].is_empty() && f[5].is_empty() {
            say!("    待機中", "    waiting");
        } else {
            say!("    接続中: {}（{}）", "    connected: {} ({})", f[4], f[5]);
        }
    }
    0
}

fn host_name() -> String {
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let h: String = h.trim().split('.').next().unwrap_or("").chars().take(30).collect();
    if h.is_empty() { "pomera".into() } else { h }
}

/// Started by systemd. The options are for tests on a development machine.
fn run(args: &[String]) -> i32 {
    let option = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let state = std::env::var("STATE_DIRECTORY").unwrap_or_else(|_| ".".into());
    let settings = daemon::Settings {
        prefix: option("--name").unwrap_or_else(host_name),
        status: option("--status").unwrap_or_else(|| daemon::STATUS.into()).into(),
        state: Path::new(&state).join("ports"),
        address: option("--address").and_then(|a| a.parse().ok()),
    };
    match daemon::run(settings) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_none_or(|a| a != "run") {
        // End quietly when the output is cut, as in `pomera-rtpmidi status | head -1`.
        // SAFETY: restores the default action.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let plain = args.get(1).is_some_and(|a| a == "--plain");
    let known = args.len() <= 1 || (plain && args.len() == 2) || args[0] == "run";
    match args.first().map(String::as_str).filter(|_| known || args.is_empty()) {
        Some("on") => on(plain),
        Some("off") => off(plain),
        Some("status") => status(plain),
        None if args.is_empty() => status(false),
        Some("run") => run(&args[1..]),
        Some("--version") => {
            println!("pomera-rtpmidi {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            say!(
                "使い方: pomera-rtpmidi on|off|status\n  on      ネットワークからの MIDI 受信を始めます（現在つながっているネットワークのみ）\n  off     受信を停止し、ポートを閉じます\n  status  今の状態と接続先の一覧を表示します",
                "usage: pomera-rtpmidi on|off|status\n  on      receive MIDI from the network (only the one you are on now)\n  off     stop and close all ports\n  status  show the state and the destinations"
            );
            USAGE
        }
    }
}
