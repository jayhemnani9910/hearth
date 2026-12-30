//! End-to-end tests: real hearthd processes, real PTYs, real programs,
//! driven through the public protocol and CLI. Run `cargo build` first so
//! the `hearth` CLI binary exists next to hearthd.

use hearth_core::conn::{Client, ConnectError, Incoming, Target};
use hearth_core::proto::{self, Frame};
use hearthd::model::Model;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

struct Daemon {
    child: Option<Child>,
    dir: PathBuf,
    sock: PathBuf,
}

fn bin(name: &str) -> PathBuf {
    let p = PathBuf::from(env!("CARGO_BIN_EXE_hearthd")).with_file_name(name);
    assert!(p.exists(), "{} missing: run `cargo build` before the tests", p.display());
    p
}

impl Daemon {
    fn dir() -> PathBuf {
        let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or("/tmp".into());
        let d = PathBuf::from(base).join(format!("he2e-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(d.join("cfg")).unwrap();
        d
    }

    fn start(dir: PathBuf, config: Option<&str>, args: &[&str]) -> Daemon {
        Self::start_with(dir, config, args, &[])
    }

    fn start_with(dir: PathBuf, config: Option<&str>, args: &[&str], env: &[(&str, &str)]) -> Daemon {
        if let Some(c) = config {
            std::fs::write(dir.join("cfg/config.lua"), c).unwrap();
        }
        let sock = dir.join("s.sock");
        let mut cmd = Command::new(bin("hearthd"));
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(std::fs::File::create(dir.join("daemon.log")).unwrap());
        for (k, v) in Self::env_for(&dir) {
            cmd.env(k, v);
        }
        cmd.envs(env.iter().copied());
        let child = cmd.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(&sock).is_err() {
            assert!(Instant::now() < deadline, "daemon did not start: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(20));
        }
        Daemon { child: Some(child), dir, sock }
    }

    fn new(config: Option<&str>) -> Daemon {
        Self::start(Self::dir(), config, &["--no-persist"])
    }

    fn env_for(dir: &Path) -> Vec<(String, String)> {
        vec![
            ("HEARTH_RUNTIME_DIR".into(), dir.display().to_string()),
            ("HEARTH_SOCKET".into(), dir.join("s.sock").display().to_string()),
            ("HEARTH_STATE_DIR".into(), dir.join("state").display().to_string()),
            ("HEARTH_CONFIG_DIR".into(), dir.join("cfg").display().to_string()),
            // Debug builds panic on this output (see block.rs `test_panic`).
            ("HEARTH_TEST_PANIC_ON".into(), "HEARTH-TEST-PANIC-7f3a".into()),
            // Whoever runs the tests may do so in one of these.
            ("TMUX".into(), dir.join("no-tmux,1,0").display().to_string()),
            ("TMUX_PANE".into(), "0".into()),
            ("STY".into(), "1.none".into()),
        ]
    }

    fn client(&self) -> (Client, Receiver<Incoming>) {
        Client::connect(&Target::Unix(self.sock.clone()), "app", "e2e").unwrap()
    }

    fn cli(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(bin("hearth"));
        cmd.args(args).env_remove("HEARTH_BLOCK").env_remove("HEARTH_SESSION");
        for (k, v) in Self::env_for(&self.dir) {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn stop(&mut self, signal: i32) {
        if let Some(mut c) = self.child.take() {
            unsafe { libc::kill(c.id() as i32, signal) };
            let _ = c.wait();
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop(libc::SIGTERM);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn call(c: &Client, m: &str, p: Value) -> Value {
    c.call_timeout(m, p, Duration::from_secs(20)).unwrap_or_else(|e| panic!("{m}: {e}"))
}

fn sh(script: &str) -> Value {
    json!(["sh", "-c", script])
}

fn new_session(c: &Client, cmd: Value) -> String {
    let v = call(c, "session.create", json!({"command": cmd, "cols": 60, "rows": 12}));
    v["block"].as_str().unwrap().to_string()
}

fn new_session_in(c: &Client, dir: &str, cmd: Value) -> String {
    call(c, "session.create", json!({"cwd": dir, "command": cmd}))["block"].as_str().unwrap().to_string()
}

fn wait_text(c: &Client, block: &str, text: &str) {
    call(c, "terminal.wait_text", json!({"block": block, "text": text, "timeout_ms": 10000}));
}

/// Collects a subscription's stream: snapshot + data with continuity checks.
struct Stream {
    sub: u32,
    snapshot: Option<(u64, Vec<u8>)>,
    data: Vec<u8>,
    next: u64,
}

impl Stream {
    fn new(sub: u32) -> Stream {
        Stream { sub, snapshot: None, data: vec![], next: 0 }
    }
    fn take(&mut self, m: &Incoming) {
        match m {
            Incoming::Snapshot { sub, offset, bytes } if *sub == self.sub => {
                self.snapshot = Some((*offset, bytes.clone()));
                self.next = *offset;
            }
            Incoming::Data { sub, offset, bytes } if *sub == self.sub => {
                assert_eq!(*offset, self.next, "sub {} gap/duplicate: got offset {offset}, expected {}", self.sub, self.next);
                self.next += bytes.len() as u64;
                self.data.extend_from_slice(bytes);
            }
            _ => {}
        }
    }
    fn model(&self, cols: u16, rows: u16) -> Model {
        let mut m = Model::new(cols, rows, 100_000);
        m.advance(&self.snapshot.as_ref().expect("snapshot").1);
        m.advance(&self.data);
        m.take_effects();
        m
    }
}

fn drain(rx: &Receiver<Incoming>, streams: &mut [&mut Stream], quiet: Duration) {
    while let Ok(m) = rx.recv_timeout(quiet) {
        for s in streams.iter_mut() {
            s.take(&m);
        }
    }
}

// ---- P01/P02: server owns programs --------------------------------------

#[test]
fn p02_client_exit_and_crash_keep_the_same_process() {
    let d = Daemon::new(None);
    let file = d.dir.join("count");
    let (c, _rx) = d.client();
    let b = new_session(&c, sh(&format!("i=0; while :; do i=$((i+1)); echo $i >> {}; echo tick $i; sleep 0.05; done", file.display())));
    let before = call(&c, "block.info", json!({"block": b}));
    call(&c, "terminal.attach", json!({"block": b}));
    drop(c); // clean client exit
    // A client process killed with SIGKILL while attached.
    let mut crash = Command::new(bin("hearth"))
        .args(["events"])
        .envs(Daemon::env_for(&d.dir))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    crash.kill().unwrap();
    let _ = crash.wait();
    let n1: u64 = std::fs::read_to_string(&file).unwrap().lines().last().unwrap().parse().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let (c, _rx) = d.client();
    let after = call(&c, "block.info", json!({"block": b}));
    let n2: u64 = std::fs::read_to_string(&file).unwrap().lines().last().unwrap().parse().unwrap();
    assert_eq!(before["pid"], after["pid"]);
    assert_eq!(before["start_time"], after["start_time"], "same process, not a new one with a reused pid");
    assert!(after["exit"].is_null());
    assert!(n2 > n1, "program kept running while detached ({n1} -> {n2})");
    let sessions = call(&c, "session.list", json!({}));
    assert_eq!(sessions.as_array().unwrap().len(), 1, "no replacement session/shell appeared");
}

#[test]
fn p01_cli_autostarts_a_personal_server_offline() {
    let dir = Daemon::dir();
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["--json", "new", "--", "sh", "-c", "echo ready; sleep 5"]);
    let env = Daemon::env_for(&dir);
    for (k, v) in &env {
        cmd.env(k, v);
    }
    cmd.env("HEARTHD", bin("hearthd"));
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let (c, _rx) = Client::connect(&Target::Unix(dir.join("s.sock")), "cli", "t").unwrap();
    wait_text(&c, v["block"].as_str().unwrap(), "ready");
    let st = call(&c, "server.status", json!({}));
    assert_eq!(st["auto_exit"], true);
    call(&c, "server.stop", json!({"force": true}));
    let _ = std::fs::remove_dir_all(&dir);
}

/// In one cgroup, a program that runs out of memory takes all terminals along.
#[test]
fn each_terminal_has_a_systemd_scope() {
    let manager = Command::new("systemctl").args(["--user", "show-environment"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !manager.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no systemd user manager");
        return;
    }
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let own = std::fs::read_to_string(format!("/proc/{}/cgroup", d.child.as_ref().unwrap().id())).unwrap();
    let mut seen = vec![own.trim().to_string()];
    for _ in 0..2 {
        // Read by the program itself, as the first thing it does.
        let b = new_session(&c, sh("cat /proc/self/cgroup; echo rea''dy; exec sleep 60"));
        wait_text(&c, &b, "ready");
        let info = call(&c, "block.info", json!({"block": b}));
        let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", info["pid"])).unwrap().trim().to_string();
        assert!(cgroup.ends_with(&format!("/hearth-{}.scope", info["generation"].as_str().unwrap())), "{cgroup}");
        let shown = call(&c, "terminal.capture", json!({"block": b, "join": true}))["content"].as_str().unwrap().to_string();
        assert!(shown.contains(&cgroup), "it was there from the start: {shown}");
        assert!(!seen.contains(&cgroup));
        seen.push(cgroup);
    }
    // Nothing stays behind, also when the server ends.
    call(&c, "server.stop", json!({"force": true}));
    for g in &seen[1..] {
        let dir = PathBuf::from(format!("/sys/fs/cgroup{}", g.trim_start_matches("0::")));
        let deadline = Instant::now() + Duration::from_secs(5);
        while dir.exists() {
            assert!(Instant::now() < deadline, "{} is still there", dir.display());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// As installed: a program that ignores the hangup ends with the service,
/// however that ends.
#[test]
fn programs_end_with_the_service() {
    let systemctl = |args: &[&str]| Command::new("systemctl").arg("--user").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !systemctl(&["show-environment"]) {
        eprintln!("skipped: no systemd user manager");
        return;
    }
    struct Unit(String);
    impl Drop for Unit {
        fn drop(&mut self) {
            let _ = Command::new("systemctl").args(["--user", "stop", &self.0]).stderr(Stdio::null()).status();
        }
    }
    // Its directory, and a server that is not used.
    let d = Daemon::new(None);
    let sock = d.dir.join("service.sock");
    let unit = Unit(format!("hearth-test-{}", std::process::id()));
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--quiet", "--collect", "--property=Restart=on-failure", "--property=RestartSec=100ms", "--unit", &unit.0]);
    for (k, v) in [("HEARTH_RUNTIME_DIR", d.dir.clone()), ("HEARTH_SOCKET", sock.clone()), ("HEARTH_STATE_DIR", d.dir.join("service")), ("HEARTH_CONFIG_DIR", d.dir.join("none"))] {
        cmd.arg(format!("--setenv={k}={}", v.display()));
    }
    assert!(cmd.arg(env!("CARGO_BIN_EXE_hearthd")).status().unwrap().success());
    let mut last = Value::Null;
    for how in [vec!["restart"], vec!["kill", "--signal=KILL"], vec!["stop"]] {
        let deadline = Instant::now() + Duration::from_secs(15);
        let c = loop {
            assert!(Instant::now() < deadline, "no server after {last}");
            if let Ok((c, _)) = Client::connect(&Target::Unix(sock.clone()), "cli", "t")
                && let Ok(st) = c.call("server.status", json!({}))
                && st["incarnation"] != last {
                    last = st["incarnation"].clone();
                    break c;
                }
            std::thread::sleep(Duration::from_millis(50));
        };
        let b = new_session(&c, sh("nohup sleep 600 >/dev/null 2>&1 & echo pid-$!-; exec sleep 600"));
        wait_text(&c, &b, "-");
        let shown = call(&c, "terminal.capture", json!({"block": b}))["content"].as_str().unwrap().to_string();
        let pid = shown.split('-').nth(1).unwrap().to_string();
        assert!(Path::new("/proc").join(&pid).exists());
        let mut args = how.clone();
        args.push(&unit.0);
        assert!(systemctl(&args), "{how:?}");
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z ")) {
            assert!(Instant::now() < deadline, "{pid} still runs after {how:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// ---- P03: exact terminal state on attach ----------------------------------

#[test]
fn p03_repeated_attach_during_output_is_exact() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    let b = new_session(&c, sh("read go; i=0; while [ $i -lt 4000 ]; do i=$((i+1)); printf '\\033[3%dm%05d \\303\\251 \\346\\227\\245\\346\\234\\254\\033[0m\\n' $((i%8)) $i; done; printf END; sleep 2"));
    let mut streams = vec![];
    for n in 0..12 {
        let v = call(&c, "terminal.attach", json!({"block": b}));
        streams.push(Stream::new(v["sub"].as_u64().unwrap() as u32));
        if n == 0 {
            // Only now, so that it prints while the others attach.
            call(&c, "terminal.send_keys", json!({"block": b, "keys": ["Enter"]}));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    wait_text(&c, &b, "END");
    let fin = call(&c, "terminal.attach", json!({"block": b}));
    let mut last = Stream::new(fin["sub"].as_u64().unwrap() as u32);
    {
        let mut refs: Vec<&mut Stream> = streams.iter_mut().collect();
        refs.push(&mut last);
        drain(&rx, &mut refs, Duration::from_millis(500));
    }
    let server_text = call(&c, "terminal.capture", json!({"block": b, "history": true}))["content"].as_str().unwrap().to_string();
    assert!(server_text.contains("04000"));
    let offsets: Vec<u64> = streams.iter().map(|s| s.snapshot.as_ref().unwrap().0).collect();
    assert!(offsets.windows(2).any(|w| w[0] != w[1]), "attaches happened at different offsets: {offsets:?}");
    for s in streams.iter().chain(std::iter::once(&last)) {
        let mut m = s.model(60, 12);
        assert_eq!(m.capture_text(true, false), server_text, "sub {} (snapshot at {}) diverged", s.sub, s.snapshot.as_ref().unwrap().0);
        assert_eq!(m.snapshot(), last.model(60, 12).snapshot(), "full state (modes, cursor, colors) diverged");
    }
}

#[test]
fn p03_alternate_screen_and_modes_survive_reattach() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    let b = new_session(&c, sh("printf 'shell line\\n'; printf '\\033[?1049h\\033[2J\\033[HTOP\\033[5;3H\\033[1;32mgreen\\033[?1h\\033[?2004h\\033]2;edit\\007READY'; sleep 30"));
    wait_text(&c, &b, "READY");
    let v = call(&c, "terminal.attach", json!({"block": b}));
    let mut s = Stream::new(v["sub"].as_u64().unwrap() as u32);
    drain(&rx, &mut [&mut s], Duration::from_millis(300));
    let m = s.model(60, 12);
    let server = call(&c, "terminal.capture", json!({"block": b}));
    assert!(server["alternate_screen"] == true);
    assert!(m.alt_screen());
    assert_eq!(m.capture_text(false, false), server["content"].as_str().unwrap());
    use alacritty_terminal::term::TermMode;
    assert!(m.mode().contains(TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE));
    assert_eq!(m.title.as_deref(), Some("edit"));
    assert_eq!(m.cursor(), (4, 12));
}

#[test]
fn p03_detached_output_is_drained() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    // 8 MiB with no viewer attached: far above the PTY buffer.
    let b = new_session(&c, sh("head -c 8388608 /dev/zero | tr '\\0' x; echo; echo FINISHED"));
    let t = Instant::now();
    let r = call(&c, "terminal.wait", json!({"block": b, "timeout_ms": 20000}));
    assert_eq!(r["code"], 0);
    assert!(t.elapsed() < Duration::from_secs(20));
    let info = call(&c, "block.info", json!({"block": b}));
    assert!(info["output_bytes"].as_u64().unwrap() > 8_000_000);
}

#[test]
fn p03_server_is_the_only_query_responder() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let script = "printf '\\033[3;5H\\033[6n'; IFS= read -rsd R -t 3 a && echo \"got1:${a#*[}\"; IFS= read -rsd R -t 1 b && echo got2 || echo none2; sleep 5";
    // Zero viewers.
    let b0 = new_session(&c, json!(["bash", "--norc", "--noprofile", "-c", script]));
    wait_text(&c, &b0, "none2");
    let t = call(&c, "terminal.capture", json!({"block": b0}))["content"].as_str().unwrap().to_string();
    assert!(t.contains("got1:3;5"), "{t}");
    // Two viewers attached (protocol clients never answer; the GUI filters queries).
    let (c2, _rx2) = d.client();
    let b2 = new_session(&c, json!(["bash", "--norc", "--noprofile", "-c", format!("sleep 0.5; {script}")]));
    call(&c, "terminal.attach", json!({"block": b2}));
    call(&c2, "terminal.attach", json!({"block": b2}));
    wait_text(&c, &b2, "none2");
    let t = call(&c, "terminal.capture", json!({"block": b2}))["content"].as_str().unwrap().to_string();
    assert!(t.contains("got1:3;5") && !t.contains("got2"), "{t}");
}

// ---- P04-P07: structure, independence, geometry ----------------------------

#[test]
fn p04_p05_structure_ids_and_layout() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let v = call(&c, "session.create", json!({"name": "proj"}));
    let (s, w1, b1) = (v["session"].as_str().unwrap().to_string(), v["window"].as_str().unwrap().to_string(), v["block"].as_str().unwrap().to_string());
    let w2 = call(&c, "window.create", json!({"session": s, "name": "logs"}))["window"].as_str().unwrap().to_string();
    let b2 = call(&c, "block.split", json!({"block": b1, "direction": "right"}))["block"].as_str().unwrap().to_string();
    let b3 = call(&c, "block.split", json!({"block": b2, "direction": "down"}))["block"].as_str().unwrap().to_string();
    call(&c, "block.resize", json!({"block": b1, "direction": "right", "amount": 0.1}));
    call(&c, "layout.balance", json!({"window": w1}));
    call(&c, "block.zoom", json!({"block": b3}));
    call(&c, "block.swap", json!({"block": b1, "other": b3}));
    // Focusing one it hides ends it. An app only tells where its keyboard was.
    let zoom_and_focus = || {
        let w = call(&c, "session.view", json!({"session": s}))["windows"][0].clone();
        (w["zoom"].clone(), w["focus"].clone())
    };
    call(&c, "block.focus", json!({"block": b2}));
    assert_eq!(zoom_and_focus(), (json!(b3), json!(b3)));
    let (cli, _rx) = Client::connect(&Target::Unix(d.sock.clone()), "cli", "e2e").unwrap();
    call(&cli, "block.focus", json!({"block": b2}));
    assert_eq!(zoom_and_focus(), (json!(null), json!(b2)));
    call(&c, "block.zoom", json!({"block": b3}));
    call(&c, "session.rename", json!({"session": s, "name": "renamed"}));
    call(&c, "window.move", json!({"window": w2, "index": 0}));
    let view = call(&c, "session.view", json!({"session": s}));
    assert_eq!(view["name"], "renamed");
    assert_eq!(view["windows"][0]["id"], w2.as_str(), "reordered, same id");
    assert_eq!(view["windows"][1]["id"], w1.as_str());
    assert_eq!(view["windows"][1]["zoom"], b3.as_str());
    // Ambiguous names fail before mutation.
    call(&c, "session.create", json!({"name": "dup"}));
    call(&c, "session.create", json!({"name": "dup"}));
    let e = c.call("session.rename", json!({"session": "dup", "name": "x"})).unwrap_err();
    assert_eq!(e.code, "ambiguous");
    assert_eq!(call(&c, "session.list", json!({})).as_array().unwrap().iter().filter(|s| s["name"] == "dup").count(), 2);
    // Closing the last pane of a window closes the window; ids are not reused.
    call(&c, "window.close", json!({"window": w2}));
    let b4 = call(&c, "block.split", json!({"block": b2, "direction": "left"}))["block"].as_str().unwrap().to_string();
    for old in [&b1, &b2, &b3] {
        assert_ne!(&b4, old);
    }
    let view = call(&c, "session.view", json!({"session": s}));
    assert_eq!(view["windows"].as_array().unwrap().len(), 1);
    // CLI over the same server: stable JSON.
    let out = d.cli(&["--json", "ls"]);
    let ls: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(ls.as_array().unwrap().iter().any(|x| x["id"] == s.as_str()));
}

#[test]
fn p06_p07_size_ownership_and_independent_viewers() {
    let d = Daemon::new(None);
    let (a, rxa) = d.client();
    let (b, rxb) = d.client();
    let blk = new_session(&a, json!(["sh"]));
    let sa = call(&a, "terminal.attach", json!({"block": blk}))["sub"].as_u64().unwrap();
    let sb = call(&b, "terminal.attach", json!({"block": blk}))["sub"].as_u64().unwrap();
    let r = call(&a, "terminal.resize", json!({"sub": sa, "cols": 100, "rows": 30}));
    assert_eq!(r["applied"], true, "first viewer to report a size owns an unowned block");
    let r = call(&b, "terminal.resize", json!({"sub": sb, "cols": 50, "rows": 15}));
    assert_eq!(r["applied"], false, "non-owner preference does not resize the PTY");
    let info = call(&a, "block.info", json!({"block": blk}));
    assert_eq!((info["cols"].as_u64(), info["rows"].as_u64()), (Some(100), Some(30)));
    // Resize ping-pong: only the owner's sizes apply.
    for i in 0..40 {
        let _ = a.call("terminal.resize", json!({"sub": sa, "cols": 100 + (i % 2), "rows": 30}));
        let _ = b.call("terminal.resize", json!({"sub": sb, "cols": 50 + (i % 2), "rows": 15}));
    }
    let info = call(&a, "block.info", json!({"block": blk}));
    assert!(info["cols"].as_u64().unwrap() >= 100);
    // Typing transfers ownership; the new owner's size applies.
    b.send_input(sb as u32, 1, b"true\r").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let info = call(&a, "block.info", json!({"block": blk}));
    assert_eq!((info["cols"].as_u64(), info["rows"].as_u64()), (Some(51), Some(15)), "{info}");
    assert_eq!(info["owner"], b.welcome["client_id"]);
    // Both viewers were told, in stream order.
    let resized = |rx: &Receiver<Incoming>| rx.try_iter().filter(|m| matches!(m, Incoming::Event(v) if v["event"] == "terminal.resized")).count();
    assert!(resized(&rxa) >= 2 && resized(&rxb) >= 2);
    // Viewer independence: B detaching doesn't affect A's stream.
    call(&b, "terminal.detach", json!({"sub": sb}));
    a.send_input(sa as u32, 1, b"echo still-here\r").unwrap();
    wait_text(&a, &blk, "still-here");
    // Owner disconnect hands ownership back.
    drop(b);
    std::thread::sleep(Duration::from_millis(300));
    let info = call(&a, "block.info", json!({"block": blk}));
    assert_eq!(info["owner"], a.welcome["client_id"]);
    assert_eq!(info["cols"].as_u64(), Some(101));
}

#[test]
fn stopping_the_server_ends_programs_that_ignore_sighup() {
    for how in ["stop", "sigterm"] {
        let mut d = Daemon::new(None);
        let (c, _rx) = d.client();
        let pidfile = d.dir.join("pid");
        let b = new_session(&c, sh(&format!("trap '' HUP; echo $$ > {}; echo ready; exec sleep 600", pidfile.display())));
        wait_text(&c, &b, "ready");
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        if how == "stop" {
            call(&c, "server.stop", json!({"force": true}));
        } else {
            unsafe { libc::kill(d.child.as_ref().unwrap().id() as i32, libc::SIGTERM) };
        }
        let mut child = d.child.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{how}: server did not exit");
            std::thread::sleep(Duration::from_millis(50));
        }
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if alive {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(!alive, "{how}: a program that ignores SIGHUP outlived the server");
    }
}

#[test]
fn attaching_to_a_huge_colored_history_keeps_the_connection() {
    let d = Daemon::new(Some("hearth.set{ history = 4000 }"));
    let (c, _rx) = d.client();
    // About 16 MB of history: a truecolor change on every one of 200 cells.
    let script = r#"awk 'BEGIN { for (l = 0; l < 4100; l++) { s = ""; for (i = 0; i < 200; i++) s = s sprintf("\033[38;2;%d;%d;9mx", i, l % 256); print s } print "\033[0mbig-done" }'; sleep 600"#;
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script], "cols": 200, "rows": 20}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.wait_text", json!({"block": b, "text": "big-done", "timeout_ms": 60000}));
    let (v, rx) = d.client();
    let sub = call(&v, "terminal.attach", json!({"block": b}))["sub"].as_u64().unwrap() as u32;
    let deadline = Instant::now() + Duration::from_secs(20);
    let snap = loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Incoming::Snapshot { sub: s, bytes, .. }) if s == sub => break bytes,
            Ok(Incoming::Closed(r)) => panic!("connection closed on attach: {r}"),
            _ => assert!(Instant::now() < deadline, "no snapshot"),
        }
    };
    assert!(snap.len() <= 12 << 20 && snap.len() > 11 << 20, "{} bytes", snap.len());
    let rows = snap.iter().filter(|b| **b == b'\n').count();
    assert!(rows < 3900, "history too small to test the cap: all {rows} rows fit");
    // The link is still up.
    assert_eq!(call(&v, "block.info", json!({"block": b}))["id"], b.as_str());
}

#[test]
fn a_failed_connection_says_why() {
    let ssh = |script: &str| match Client::connect(&Target::Command(vec!["sh".into(), "-c".into(), script.into()]), "app", "t") {
        Err(e) => e.to_string(),
        Ok(_) => panic!("connected"),
    };
    assert_eq!(ssh("echo Warning >&2; echo 'me@box: Permission denied (publickey).' >&2; exit 255"), "host unreachable: me@box: Permission denied (publickey).");
    assert_eq!(ssh("exit 1"), "connection rejected: server closed the connection during handshake");
    // Something that accepts and never answers is given up on.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let t0 = Instant::now();
    assert!(Client::connect(&Target::Tcp(l.local_addr().unwrap().to_string()), "app", "t").is_err());
    assert!(t0.elapsed() < Duration::from_secs(25));
}

#[test]
fn attaching_several_big_terminals_at_once_keeps_the_connection() {
    let d = Daemon::new(Some("hearth.set{ history = 2000 }"));
    let (c, _rx) = d.client();
    let script = r#"awk 'BEGIN { for (l = 0; l < 2100; l++) { s = ""; for (i = 0; i < 100; i++) s = s sprintf("\033[38;2;%d;%d;9mx", i, l % 256); print s } print "\033[0mbig-done" }'; sleep 600"#;
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script], "cols": 100, "rows": 20}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.wait_text", json!({"block": b, "text": "big-done", "timeout_ms": 60000}));
    // A window over a slow link: asks for every pane of a tab, reads later.
    let mut s = std::os::unix::net::UnixStream::connect(d.dir.join("s.sock")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let hello = json!({"type": "hello", "protocol": proto::PROTOCOL, "min_version": proto::PROTOCOL_VERSION, "max_version": proto::PROTOCOL_VERSION, "client": {"kind": "app", "name": "slow", "version": "0"}});
    proto::write_frame(&mut s, &Frame::Json(hello)).unwrap();
    for id in 1..=6 {
        proto::write_frame(&mut s, &Frame::Json(json!({"type": "request", "id": id, "method": "terminal.attach", "params": {"block": b}}))).unwrap();
    }
    std::thread::sleep(Duration::from_secs(1));
    let (mut answers, mut bytes) = (0, 0);
    while answers < 6 {
        match proto::read_frame(&mut s).unwrap().expect("connection closed") {
            Frame::Json(v) if v["type"] == "response" => {
                assert_eq!(v["ok"], true, "{v}");
                answers += 1;
            }
            Frame::Json(v) => assert_ne!(v["type"], "close", "{v}"),
            Frame::Snapshot { bytes: b, .. } => bytes += b.len(),
            _ => {}
        }
    }
    assert!(bytes > 16 << 20, "history too small to fill the queue: {bytes}");
}

#[test]
fn sigterm_ends_programs_without_closing_sessions_on_clients() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    // Plain shells (no command) are closed when they exit. The second ignores
    // SIGHUP, so the server is still up while the first one's exit arrives.
    for text in ["echo rea''dy\r", "trap '' HUP; echo rea''dy\r"] {
        let b = call(&c, "session.create", json!({}))["block"].as_str().unwrap().to_string();
        call(&c, "terminal.send_text", json!({"block": b, "text": text}));
        wait_text(&c, &b, "ready");
    }
    call(&c, "events.subscribe", json!({}));
    unsafe { libc::kill(d.child.as_ref().unwrap().id() as i32, libc::SIGTERM) };
    let mut events = vec![];
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Incoming::Event(v)) => events.push(v["event"].as_str().unwrap_or("").to_string()),
            Ok(Incoming::Closed(_)) => break,
            _ => assert!(Instant::now() < deadline, "server did not close the connection"),
        }
    }
    assert!(!events.iter().any(|e| e == "session.closed" || e == "session.changed"), "{events:?}");
}

#[test]
fn detaching_the_size_owner_hands_the_size_to_the_other_viewer() {
    let d = Daemon::new(None);
    let (a, _rxa) = d.client();
    let (b, _rxb) = d.client();
    let blk = new_session(&a, json!(["sh"]));
    let sa = call(&a, "terminal.attach", json!({"block": blk}))["sub"].as_u64().unwrap();
    call(&a, "terminal.resize", json!({"sub": sa, "cols": 100, "rows": 30}));
    let sb = call(&b, "terminal.attach", json!({"block": blk}))["sub"].as_u64().unwrap();
    call(&b, "terminal.resize", json!({"sub": sb, "cols": 50, "rows": 15}));
    call(&b, "block.own", json!({"block": blk, "mode": "take"}));
    let info = call(&a, "block.info", json!({"block": blk}));
    assert_eq!((info["owner"].clone(), info["cols"].as_u64()), (b.welcome["client_id"].clone(), Some(50)));
    // B stays connected (another session, say) but no longer views this block.
    call(&b, "terminal.detach", json!({"sub": sb}));
    let info = call(&a, "block.info", json!({"block": blk}));
    assert_eq!((info["owner"].clone(), info["cols"].as_u64()), (a.welcome["client_id"].clone(), Some(100)), "{info}");
}

// ---- P10-like transport: resume, slow viewer ---------------------------------

#[test]
fn resume_within_window_and_fresh_attach_after() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    let b = new_session(&c, sh("i=0; while [ $i -lt 200 ]; do i=$((i+1)); echo line $i; sleep 0.01; done; echo DONE; sleep 30"));
    let v = call(&c, "terminal.attach", json!({"block": b}));
    let generation = v["generation"].as_str().unwrap().to_string();
    let mut s = Stream::new(v["sub"].as_u64().unwrap() as u32);
    drain(&rx, &mut [&mut s], Duration::from_millis(200));
    let have = s.next;
    drop(c); // connection lost
    let (c, rx) = d.client();
    wait_text(&c, &b, "DONE");
    let v = call(&c, "terminal.attach", json!({"block": b, "resume": {"generation": generation, "offset": have}}));
    assert_eq!(v["mode"], "resume");
    let mut r = Stream { sub: v["sub"].as_u64().unwrap() as u32, snapshot: s.snapshot.clone(), data: s.data.clone(), next: have };
    drain(&rx, &mut [&mut r], Duration::from_millis(300));
    let server = call(&c, "terminal.capture", json!({"block": b, "history": true}));
    assert_eq!(r.model(60, 12).capture_text(true, false), server["content"].as_str().unwrap(), "resumed state is exact");
    // Wrong generation (e.g. another server incarnation) -> fresh snapshot.
    let v = call(&c, "terminal.attach", json!({"block": b, "resume": {"generation": "old-x", "offset": have}}));
    assert_eq!(v["mode"], "snapshot");
    // Offset beyond what exists -> fresh snapshot, never garbage.
    let v = call(&c, "terminal.attach", json!({"block": b, "resume": {"generation": generation, "offset": 1u64 << 40}}));
    assert_eq!(v["mode"], "snapshot");
}

/// What was printed for another width than the viewer has now would wrap in
/// other places there. Other rows do no harm: a banner takes some at each drop.
#[test]
fn a_resume_brings_nothing_printed_for_another_width() {
    let d = Daemon::new(None);
    let attach = |c: &Client, b: &str, (cols, rows): (u32, u32), resume: Value| call(c, "terminal.attach", json!({"block": b, "cols": cols, "rows": rows, "resume": resume}));
    // The size on return, then what happens meanwhile: a size, or output.
    for (back, meanwhile, want) in [
        ((80, 24), &[None][..], "resume"),
        ((80, 20), &[None], "resume"),
        ((80, 24), &[Some((80, 9)), None, Some((80, 30)), None], "resume"),
        ((60, 24), &[], "resume"),
        ((60, 24), &[None], "snapshot"),
        ((80, 24), &[Some((40, 12)), None], "snapshot"),
        ((80, 24), &[Some((40, 12)), None, Some((80, 24)), None], "snapshot"),
        ((80, 24), &[Some((40, 12)), Some((80, 24)), None], "resume"),
    ] {
        let (c, rx) = d.client();
        let b = new_session(&c, sh("stty -echo; echo ready; exec cat"));
        wait_text(&c, &b, "ready");
        let v = attach(&c, &b, (80, 24), Value::Null);
        let mut s = Stream::new(v["sub"].as_u64().unwrap() as u32);
        drain(&rx, &mut [&mut s], Duration::from_millis(100));
        drop(c);
        let (o, _rx) = d.client();
        let sub = call(&o, "terminal.attach", json!({"block": b}))["sub"].clone();
        for (n, what) in meanwhile.iter().enumerate() {
            match what {
                Some((cols, rows)) => {
                    call(&o, "block.own", json!({"block": b, "mode": "take"}));
                    call(&o, "terminal.resize", json!({"sub": sub, "cols": cols, "rows": rows}));
                }
                None => {
                    call(&o, "terminal.send_text", json!({"block": b, "text": format!("out {n}\r")}));
                    wait_text(&o, &b, &format!("out {n}"));
                }
            }
        }
        drop(o);
        let (c, _rx) = d.client();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !call(&c, "block.info", json!({"block": b}))["owner"].is_null() {
            assert!(Instant::now() < deadline, "the size is still taken");
            std::thread::sleep(Duration::from_millis(10));
        }
        let v = attach(&c, &b, back, json!({"generation": v["generation"], "offset": s.next}));
        assert_eq!(v["mode"], want, "{back:?} after {meanwhile:?}");
    }
    // One without the size had another width all the time.
    let (c, rx) = d.client();
    let b = new_session(&c, sh("stty -echo; echo ready; exec cat"));
    wait_text(&c, &b, "ready");
    attach(&c, &b, (80, 24), Value::Null);
    let (o, orx) = d.client();
    let v = attach(&o, &b, (60, 24), Value::Null);
    let mut s = Stream::new(v["sub"].as_u64().unwrap() as u32);
    call(&c, "terminal.send_text", json!({"block": b, "text": "seen\r"}));
    wait_text(&c, &b, "seen");
    drain(&orx, &mut [&mut s], Duration::from_millis(200));
    drop((o, rx));
    call(&c, "terminal.send_text", json!({"block": b, "text": "more\r"}));
    wait_text(&c, &b, "more");
    let (o, _orx) = d.client();
    let v = attach(&o, &b, (60, 24), json!({"generation": v["generation"], "offset": s.next}));
    assert_eq!(v["mode"], "resume");
}

#[test]
fn slow_viewer_is_cut_loose_without_stalling_others() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    // More than the 8 MiB a connection may queue, so the slow viewer overflows.
    let b = new_session(&c, sh("sleep 0.5; head -c 20000000 /dev/zero | tr '\\0' y; echo; echo FINISHED; sleep 30"));
    // A raw client that attaches and then never reads.
    let mut slow = std::os::unix::net::UnixStream::connect(&d.sock).unwrap();
    proto::write_frame(&mut slow, &Frame::Json(json!({"type":"hello","protocol":"hearth.v1","min_version":1,"max_version":1,"client":{"kind":"app"}}))).unwrap();
    let mut r = std::io::BufReader::new(slow.try_clone().unwrap());
    proto::read_frame(&mut r).unwrap();
    proto::write_frame(&mut slow, &Frame::Json(json!({"type":"request","id":1,"method":"terminal.attach","params":{"block": b}}))).unwrap();
    let v = call(&c, "terminal.attach", json!({"block": b}));
    let sub = v["sub"].as_u64().unwrap() as u32;
    let t = Instant::now();
    // A debug build on a busy CI runner can need more than wait_text's 10 s,
    // so wait as long as the assertion below allows.
    c.call_timeout("terminal.wait_text", json!({"block": b, "text": "FINISHED", "timeout_ms": 30000}), Duration::from_secs(35)).unwrap();
    assert!(t.elapsed() < Duration::from_secs(30), "workload was not blocked by the slow viewer");
    // The healthy viewer received a continuous stream (Stream asserts it).
    let mut s = Stream::new(sub);
    while let Ok(m) = rx.recv_timeout(Duration::from_millis(300)) {
        s.take(&m);
    }
    assert!(s.next > 20_000_000);
    // The slow viewer is told explicitly that it lost the stream.
    slow.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut told = false;
    while let Ok(Some(f)) = proto::read_frame(&mut r) {
        if let Frame::Json(v) = f {
            if v["event"] == "terminal.lost" || v["type"] == "close" {
                told = true;
                break;
            }
        }
    }
    assert!(told, "slow viewer must get terminal.lost or close, not silent gaps");
}

// ---- P11-P13: CLI, introspection, capture, events ------------------------------

#[test]
fn p12_every_described_method_exists_and_validates() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let list = call(&c, "api.list", json!({}));
    let names: Vec<String> = list.as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect();
    assert!(names.len() >= 40);
    for n in &names {
        let desc = call(&c, "api.describe", json!({"method": n}));
        assert_eq!(desc["params"]["type"], "object", "{n}");
        // Unknown parameters are rejected by the running server for every method.
        let e = c.call(n, json!({"__bogus": 1})).unwrap_err();
        assert_eq!(e.code, "invalid_params", "{n}: {e}");
        // Methods with examples return results matching their schema.
        if !desc["example"].is_null() {
            let r = call(&c, n, desc["example"].clone());
            let ty = desc["result"]["type"].as_str().unwrap_or("any");
            match ty {
                "object" => {
                    for k in desc["result"]["required"].as_array().into_iter().flatten() {
                        assert!(!r[k.as_str().unwrap()].is_null(), "{n}: result lacks {k}: {r}");
                    }
                }
                "array" => assert!(r.is_array(), "{n}"),
                _ => {}
            }
        }
    }
    assert_eq!(c.call("no.such", json!({})).unwrap_err().code, "unknown_method");
}

#[test]
fn cli_attach_ends_with_the_programs_exit_code() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let attach = |block: &str| {
        let mut cmd = Command::new(bin("hearth"));
        cmd.args(["attach", "-t", block]).env_remove("HEARTH_BLOCK").env_remove("HEARTH_SESSION");
        for (k, v) in Daemon::env_for(&d.dir) {
            cmd.env(k, v);
        }
        // stdin stays open (a held pipe), as a terminal would.
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let mut out = String::new();
                std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut out).unwrap();
                panic!("hearth attach did not end after the program exited: {block} {out:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut out = String::new();
        std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut out).unwrap();
        (status.code(), out)
    };
    // Exits while attached.
    let b = new_session(&c, sh("sleep 1; echo bye-$((1+1)); exit 3"));
    let (code, out) = attach(&b);
    assert_eq!(code, Some(3));
    assert!(out.contains("bye-2"), "{out}");
    // Exited before the attach.
    let b = new_session(&c, sh("echo gone-$((2+2)); exit 5"));
    let _ = c.call_timeout("terminal.wait", json!({"block": b, "timeout_ms": 5000}), Duration::from_secs(10));
    let (code, out) = attach(&b);
    assert_eq!(code, Some(5));
    assert!(out.contains("gone-4"), "{out}");
    // Killed by a signal: 128 + signal, as `hearth wait` reports it.
    let b = new_session(&c, sh("sleep 1; kill -TERM $$"));
    let (code, _) = attach(&b);
    assert_eq!(code, Some(128 + 15));
    // While another terminal shows in its title that it works.
    new_session(&c, sh(r"i=0; while :; do i=$((i+1)); printf '\033]0;t%s\007' $i; sleep 0.04; done"));
    let b = new_session(&c, sh("sleep 1; echo end-$((3+3)); exit 4"));
    let (code, out) = attach(&b);
    assert_eq!(code, Some(4));
    assert!(out.contains("end-6"), "{out}");
}

#[test]
fn cli_attach_follows_its_window_at_once() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, json!(["cat"]));
    // Its window is another terminal.
    let window = new_session(&c, json!([bin("hearth"), "attach", "-t", b]));
    let size = |block: &str| {
        let i = call(&c, "block.info", json!({"block": block}));
        (i["cols"].as_u64().unwrap(), i["rows"].as_u64().unwrap())
    };
    let follow = |cols: u64| {
        call(&c, "terminal.set_size", json!({"block": window, "cols": cols, "rows": 20}));
        let deadline = Instant::now() + Duration::from_secs(10);
        while size(&b) != (cols, 20) {
            assert!(Instant::now() < deadline, "still {:?}", size(&b));
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    follow(50);
    let start = Instant::now();
    (60..72).for_each(follow);
    assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());
}

#[test]
fn cli_send_keeps_a_space_before_the_words_after_dashes() {
    let d = Daemon::new(None);
    let out = d.cli(&["--json", "run", "-p", "session", "--", "sh"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let b = v["block"].as_str().unwrap();
    assert!(d.cli(&["send", "-t", b, "echo", "got", "--", "-la"]).status.success());
    assert!(d.cli(&["keys", "-t", b, "Enter"]).status.success());
    let (c, _rx) = d.client();
    wait_text(&c, b, "got -la");
}

#[test]
fn default_cwd_may_start_with_a_tilde() {
    let d = Daemon::new(Some("hearth.set{ default_cwd = '~/..' }"));
    let (c, _rx) = d.client();
    let status = call(&c, "server.status", json!({}));
    assert_eq!(status["config"]["diagnostics"], json!([]), "{status}");
    let b = new_session(&c, sh("test \"$(pwd -P)\" = \"$(cd \"$HOME/..\" && pwd -P)\" && echo right-$((1+1)); sleep 600"));
    wait_text(&c, &b, "right-2");
    for bad in ["~/no-such-dir", "no-such-dir", "."] {
        let d = Daemon::new(Some(&format!("hearth.set{{ default_cwd = '{bad}' }}")));
        let (c, _rx) = d.client();
        let status = call(&c, "server.status", json!({}));
        assert!(status["config"]["diagnostics"][0].as_str().unwrap().contains(bad), "{status}");
        let b = new_session(&c, sh("test \"$(pwd -P)\" = \"$(cd && pwd -P)\" && echo home-$((1+1)); sleep 600"));
        wait_text(&c, &b, "home-2");
    }
}

#[test]
fn agent_status_leaves_a_scripts_input_alone() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh(&format!("printf 'a\\nb\\nc\\n' | while read x; do {} agent status working; echo item-$x; done; sleep 600", bin("hearth").display())));
    wait_text(&c, &b, "item-c");
}

#[test]
fn cli_server_stop_names_its_own_option() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    new_session(&c, sh("sleep 600"));
    let over = new_session(&c, sh("exit 3"));
    call(&c, "terminal.wait", json!({"block": over, "timeout_ms": 10000}));
    let out = d.cli(&["server", "stop"]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success() && err.contains("--force") && err.contains("1 terminal(s)") && !err.contains("force=true"), "{err}");
}

#[test]
fn cli_ls_shows_no_control_characters() {
    let s = Daemon::new(None);
    let dir = s.dir.join("a\x1b[2Jb");
    std::fs::create_dir(&dir).unwrap();
    let out = s.cli(&["new", "-n", "x\x1b]0;y\x07\nz\u{9b}2J", "-c", dir.to_str().unwrap(), "--", "sleep", "60"]);
    assert!(out.status.success(), "{out:?}");
    let ls = String::from_utf8(s.cli(&["ls"]).stdout).unwrap();
    assert!(!ls.chars().any(|c| c.is_control() && c != '\n'), "{ls:?}");
    assert!(ls.contains("x\u{fffd}]0;y") && ls.contains("a\u{fffd}[2Jb"), "{ls:?}");
    assert_eq!(ls.lines().count(), 3, "{ls:?}");
    let err = String::from_utf8(s.cli(&["kill", "-t", "b\x1b[2J"]).stderr).unwrap();
    assert!(!err.contains('\x1b'), "{err:?}");
}

#[test]
fn cli_refuses_what_it_does_not_understand() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let (mine, other) = (new_session(&c, sh("sleep 600")), new_session(&c, sh("sleep 600")));
    // Typed inside `mine`, the way people try it first.
    let kill = Command::new(bin("hearth")).args(["kill", &other]).envs(Daemon::env_for(&d.dir)).env("HEARTH_BLOCK", &mine).output().unwrap();
    assert_eq!(kill.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&kill.stderr).contains("-t"), "{kill:?}");
    for b in [&mine, &other] {
        assert_eq!(call(&c, "block.info", json!({"block": b}))["running"], true);
    }
    let help = d.cli(&["run", "--help"]);
    assert!(help.status.success() && String::from_utf8_lossy(&help.stdout).contains("usage: hearth"), "{help:?}");
    let typo = d.cli(&["run", "--", "no-such-program"]);
    assert!(String::from_utf8_lossy(&typo.stderr).contains("'no-such-program'"), "{typo:?}");
    for args in [&["ls", "--nope"][..], &["ls", "extra"], &["zoom", "-t", &mine, "--nope"], &["new", "-c", "/no/such/dir"]] {
        assert_eq!(d.cli(args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn cli_commands_run_where_they_are_typed() {
    let d = Daemon::new(None);
    let work = d.dir.join("work");
    std::fs::create_dir(&work).unwrap();
    let run = |args: &[&str]| {
        let mut cmd = Command::new(bin("hearth"));
        cmd.args(args).env_remove("HEARTH_BLOCK").env_remove("HEARTH_SESSION").envs(Daemon::env_for(&d.dir));
        cmd.current_dir(&work).output().unwrap()
    };
    let out = run(&["--json", "run", "--wait", "--", "sh", "-c", "pwd > here; exit 4"]);
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(std::fs::read_to_string(work.join("here")).unwrap().trim(), work.to_str().unwrap());
    // With --wait the ids are printed too.
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["block"].is_string(), "{v}");
}

#[test]
fn cli_ends_quietly_when_its_reader_leaves() {
    let d = Daemon::new(None);
    let run = |stdout: Stdio| {
        let mut cmd = Command::new(bin("hearth"));
        cmd.args(["api", "list"]).envs(Daemon::env_for(&d.dir)).stdout(stdout).stderr(Stdio::piped());
        cmd.output().unwrap()
    };
    let (r, w) = std::io::pipe().unwrap();
    drop(r);
    let out = run(w.into());
    assert_eq!((out.status.code(), out.stderr.len()), (Some(141), 0), "{out:?}");
    let out = run(std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap().into());
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot write the output"), "{out:?}");
}

#[test]
fn cli_action_arguments_follow_the_declared_type() {
    let d = Daemon::new(Some(
        r#"hearth.action{ name="kinds", args={{name="s",type="string"},{name="n",type="integer"}}, run=function(a) return type(a.s) .. " " .. type(a.n) .. " " .. a.s end }"#,
    ));
    let out = d.cli(&["action", "run", "kinds", "s=8080", "n=5"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "\"string number 8080\"", "{out:?}");
}

#[test]
fn cli_attach_can_use_another_detach_key() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("stty raw -echo; echo go; head -c 3 | od -An -tx1; sleep 600"));
    wait_text(&c, &b, "go");
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["attach", "-t", &b, "--detach", "ctrl-a"]).envs(Daemon::env_for(&d.dir));
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    // Ctrl-] is for the program now; Ctrl-A ends.
    child.stdin.as_mut().unwrap().write_all(b"x\x1dy").unwrap();
    wait_text(&c, &b, "78 1d 79");
    child.stdin.as_mut().unwrap().write_all(b"\x01").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0));
    // What the program may have set in the terminal around it is undone.
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut out).unwrap();
    let end = &out[out.rfind("\x1b[?1049l").unwrap()..];
    for reset in ["\x1b[?1004l", "\x1b[?6l", "\x1b[?7h", "\x1b[r\x1b[999;1H", "\x1b[0 q", "\x1b]111\x1b\\"] {
        assert!(end.contains(reset), "{reset:?} is not in {end:?}");
    }
    assert_eq!(d.cli(&["attach", "-t", &b, "--detach", "x"]).status.code(), Some(2));
}

#[test]
fn cli_attach_reports_a_lost_connection_and_takes_large_input() {
    let mut d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("stty raw -echo; echo go; head -c 20000 | wc -c; sleep 600"));
    wait_text(&c, &b, "go");
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["attach", "-t", &b]).envs(Daemon::env_for(&d.dir));
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    // One write, with stdin left open: all of it must arrive.
    child.stdin.as_mut().unwrap().write_all(&[b'x'; 20000]).unwrap();
    wait_text(&c, &b, "20000");
    drop(c);
    d.stop(libc::SIGKILL);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("attach did not end with its server");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(7));
}

#[test]
fn p11_p13_cli_json_capture_wait_and_exit_codes() {
    let d = Daemon::new(None);
    let out = d.cli(&["--json", "run", "-p", "session", "--", "sh", "-c", "printf '\\033[1;31mbold red\\033[0m <tag>\\n'; exit 7"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let b = v["block"].as_str().unwrap();
    let w = d.cli(&["wait", "-t", b, "--timeout", "5000"]);
    assert_eq!(w.status.code(), Some(7), "wait propagates the child's exit status");
    let t = d.cli(&["capture", "-t", b]);
    assert!(String::from_utf8_lossy(&t.stdout).contains("bold red <tag>"));
    let h = d.cli(&["capture", "-t", b, "--format", "html"]);
    let h = String::from_utf8_lossy(&h.stdout);
    assert!(h.contains("&lt;tag&gt;") && h.contains("font-weight:bold"), "{h}");
    let vt = d.cli(&["--json", "capture", "-t", b, "--format", "vt"]);
    let vt: Value = serde_json::from_slice(&vt.stdout).unwrap();
    let mut m = Model::new(vt["cols"].as_u64().unwrap() as u16, vt["rows"].as_u64().unwrap() as u16, 1000);
    m.advance(vt["content"].as_str().unwrap().as_bytes());
    assert!(m.capture_text(false, false).contains("bold red <tag>"));
    // Failures: nonzero, structured, nothing on stdout.
    let e = d.cli(&["capture", "-t", "b999"]);
    assert_eq!(e.status.code(), Some(3));
    assert!(e.stdout.is_empty() && !e.stderr.is_empty());
    let e = d.cli(&["capture"]);
    assert_eq!(e.status.code(), Some(2), "no target outside Hearth: usage error, not the frontmost pane");
    let e = d.cli(&["wait", "-t", b, "--text", "never", "--timeout", "300"]);
    assert_ne!(e.status.code(), Some(0));
}

#[test]
fn p13_events_are_ordered_and_bootstrap_is_atomic() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    let boot = call(&c, "session.bootstrap", json!({}));
    let seq0 = boot["seq"].as_u64().unwrap();
    let b = new_session(&c, sh("printf '\\033]2;T1\\007'; printf '\\033]7501;state=blocked:kind=permission:msg=T2s/\\033\\\\'; sleep 0.2; exit 3"));
    let mut seqs = vec![];
    let mut names = vec![];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !names.iter().any(|n: &String| n == "terminal.exit") {
        if let Ok(Incoming::Event(v)) = rx.recv_timeout(Duration::from_millis(200)) {
            if let Some(s) = v["seq"].as_u64() {
                seqs.push(s);
                names.push(v["event"].as_str().unwrap().to_string());
                if v["event"] == "terminal.status" && !v["data"]["records"].as_array().unwrap().is_empty() {
                    assert_eq!(v["data"]["records"][0]["kind"], "permission");
                }
                if v["event"] == "terminal.exit" {
                    assert_eq!(v["data"]["code"], 3);
                    assert_eq!(v["data"]["block"], b.as_str());
                }
            }
        }
    }
    assert!(seqs.iter().all(|s| *s > seq0), "events after bootstrap have higher seq");
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "contiguous, ordered: {seqs:?}");
    for n in ["session.changed", "terminal.title", "terminal.status", "terminal.exit"] {
        assert!(names.iter().any(|x| x == n), "missing {n} in {names:?}");
    }
    // Exit cleared the blocked record (working/blocked expire on exit).
    let st = call(&c, "terminal.status", json!({"block": b}));
    assert!(st["records"].as_array().unwrap().is_empty(), "{st}");
}

// ---- P14: Lua -----------------------------------------------------------------

const CONFIG: &str = r#"
local ok = pcall(hearth.call, "session.list")
hearth.bind("ctrl+shift+t", "new-tab")
hearth.bind("ctrl+a c", ok and "call-allowed" or "call-refused")
hearth.bind("hyper+x", "broken")
hearth.mode{ name = "resize", exclusive = true, bindings = { ["h"] = "grow-left", ["bad+key+zz"] = "x" } }
hearth.host{ name = "box", address = "ssh:me@box" }
hearth.set{ history = 5000, action_timeout_ms = 400, nonsense = 1 }
hearth.action{ name = "mk", title = "Make session", args = { { name = "name", type = "string", required = true }, { name = "n", type = "integer" } },
  run = function(a, ctx) local r = hearth.api.session_create{ name = a.name }; return { session = r.session, n = a.n } end }
hearth.action{ name = "spin", run = function() while true do end end }
hearth.action{ name = "boom", run = function() error("kaput") end }
hearth.action{ name = "leave", run = function() os.exit() end }
hearth.action{ name = "late", args = {{ name = "f", type = "string" }}, run = function(a) load("hearth." .. a.f)() end }
"#;

#[test]
fn p14_lua_config_actions_reload_and_errors() {
    let d = Daemon::new(Some(CONFIG));
    let (c, _rx) = d.client();
    let cfg = call(&c, "config.get", json!({}));
    let binds: Vec<&str> = cfg["bindings"].as_array().unwrap().iter().map(|b| b["action"].as_str().unwrap()).collect();
    assert_eq!(binds, ["new-tab", "call-refused"], "live API refused during load; invalid binding skipped");
    let diags = cfg["diagnostics"].to_string();
    assert!(diags.contains("hyper") && diags.contains("bad+key+zz") && diags.contains("nonsense"), "{diags}");
    assert_eq!(cfg["modes"][0]["exclusive"], true);
    assert_eq!(cfg["hosts"][0]["name"], "box");
    assert_eq!(cfg["settings"]["history"], 5000);
    // Typed arguments.
    assert_eq!(c.call("action.run", json!({"name": "mk", "args": {}})).unwrap_err().code, "invalid_params");
    assert_eq!(c.call("action.run", json!({"name": "mk", "args": {"name": "x", "n": "two"}})).unwrap_err().code, "invalid_params");
    let r = call(&c, "action.run", json!({"name": "mk", "args": {"name": "from-lua", "n": 2}}));
    assert_eq!(r["result"]["n"], 2);
    let sid = r["result"]["session"].as_str().unwrap();
    assert_eq!(call(&c, "session.view", json!({"session": sid}))["name"], "from-lua");
    // Slow callbacks are cut off and don't block the server.
    let t = Instant::now();
    assert_eq!(c.call_timeout("action.run", json!({"name": "spin"}), Duration::from_secs(10)).unwrap_err().code, "timeout");
    assert!(t.elapsed() < Duration::from_secs(5));
    let e = c.call("action.run", json!({"name": "boom"})).unwrap_err();
    assert!(e.message.contains("kaput"));
    // Not the end of the server.
    let e = c.call("action.run", json!({"name": "leave"})).unwrap_err();
    assert!(e.message.contains("use return"), "{}", e.message);
    // What says how the file is to be read comes too late in an action.
    for f in ["set{ history = 100 }", "bind('ctrl+y', 'new-tab')", "host{ name = 'x', address = 'ssh:x' }", "mode{ name = 'x' }", "action{ name = 'x', run = print }"] {
        let e = c.call("action.run", json!({"name": "late", "args": {"f": f}})).unwrap_err();
        assert!(e.message.contains("only works while config.lua loads"), "{f}: {}", e.message);
    }
    // Syntax error on reload keeps the last good configuration.
    std::fs::write(d.dir.join("cfg/config.lua"), "hearth.bind(\"ctrl+x\", \"y\"\n").unwrap();
    let r = call(&c, "config.reload", json!({}));
    assert_eq!(r["ok"], false);
    assert!(r["error"].as_str().unwrap().contains("config.lua"));
    assert_eq!(r["diagnostics"], json!([]), "of the file before");
    let cfg = call(&c, "config.get", json!({}));
    assert_eq!(cfg["actions"].as_array().unwrap().len(), 5, "previous actions still loaded");
    // A good reload replaces it.
    std::fs::write(d.dir.join("cfg/config.lua"), "hearth.action{ name = 'only', run = function() return 1 end }").unwrap();
    assert_eq!(call(&c, "config.reload", json!({}))["ok"], true);
    assert_eq!(call(&c, "action.run", json!({"name": "only"}))["result"], 1);
}

#[test]
fn p14_an_action_blocked_in_a_waiting_call_still_times_out() {
    let d = Daemon::new(Some(
        r#"
hearth.set{ action_timeout_ms = 400 }
hearth.action{ name = "wait", run = function()
  local r = hearth.api.session_create{ command = { "sleep", "600" } }
  hearth.call("terminal.wait", { block = r.block })
end }
hearth.action{ name = "text", run = function()
  local r = hearth.api.session_create{ command = { "sleep", "600" } }
  hearth.call("terminal.wait_text", { block = r.block, text = "never" })
end }
hearth.action{ name = "bad", run = function()
  local r = hearth.api.session_create{ command = { "sleep", "600" } }
  hearth.call("terminal.wait", { block = r.block, timeout_ms = "soon" })
end }
"#,
    ));
    let (c, _rx) = d.client();
    for name in ["wait", "text"] {
        let t = Instant::now();
        let e = c.call_timeout("action.run", json!({"name": name}), Duration::from_secs(10)).unwrap_err();
        assert_eq!(e.code, "timeout", "{name}: {}", e.message);
        assert!(t.elapsed() < Duration::from_secs(3), "{name} took {:?}", t.elapsed());
    }
    // A timeout of the wrong type is refused at once, not waited out.
    let t = Instant::now();
    let e = c.call_timeout("action.run", json!({"name": "bad"}), Duration::from_secs(10)).unwrap_err();
    assert!(e.message.contains("invalid_params") && t.elapsed() < Duration::from_millis(300), "{} after {:?}", e.message, t.elapsed());
}

/// `tmux kill-server` typed in a terminal would end the one outside.
#[test]
fn a_server_started_inside_tmux_or_screen_does_not_pass_that_on() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("echo \"in: [$TMUX$TMUX_PANE$STY]\"; exec cat"));
    wait_text(&c, &b, "in: []");
}

#[test]
fn programs_can_save_when_the_server_stops() {
    // One that ignores the hangup and goes when its terminal does, one that is
    // told by it and writes to the terminal meanwhile, and that one typed into
    // a shell, which is gone at once.
    let ignores = "trap '' HUP; echo ready; while read x; do :; done";
    let prints = "trap 'set -e; for i in 1 2 3 4 5; do echo saving; sleep 0.1; done; touch \"$SAVED\"; exit' HUP; echo ready; while :; do sleep 0.05; done";
    let slowly = prints.replace("1 2 3 4 5", "1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20");
    let typed = format!("export SAVED; cat > \"$SAVED.sh\" <<'END'\n{prints}\nEND\nset -m; sh \"$SAVED.sh\"");
    for (what, by_signal) in [ignores, prints, &slowly, &typed].into_iter().flat_map(|w| [(w, false), (w, true)]) {
        let mut d = Daemon::new(None);
        let (c, _rx) = d.client();
        let saved = d.dir.join("saved");
        let b = new_session(&c, sh(&format!("SAVED='{}'; {what}{}", saved.display(), if what == ignores { "; touch \"$SAVED\"" } else { "" })));
        wait_text(&c, &b, "ready");
        if by_signal {
            unsafe { libc::kill(d.child.as_ref().unwrap().id() as i32, libc::SIGTERM) };
        } else {
            call(&c, "server.stop", json!({"force": true}));
        }
        let _ = d.child.take().unwrap().wait();
        assert!(saved.exists(), "{what}, by signal: {by_signal}");
    }
}

#[test]
fn an_action_that_waits_for_another_does_not_block_them_all() {
    let d = Daemon::dir();
    let ran = d.join("ran");
    let config = format!(
        r#"hearth.set{{ action_timeout_ms = 1000 }}
hearth.action{{ name = "outer", run = function() os.execute("'{}' action run inner") end }}
hearth.action{{ name = "inner", run = function() io.open("{}", "a"):write("x"):close() end }}"#,
        bin("hearth").display(),
        ran.display()
    );
    let d = Daemon::start(d, Some(&config), &["--no-persist"]);
    let (c, _rx) = d.client();
    let t = Instant::now();
    let _ = c.call_timeout("action.run", json!({"name": "outer"}), Duration::from_secs(20));
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    // Reported as not run, so it does not run later either.
    c.call_timeout("config.reload", json!({}), Duration::from_secs(10)).unwrap();
    assert!(!ran.exists());
    c.call_timeout("action.run", json!({"name": "inner"}), Duration::from_secs(10)).unwrap();
    assert!(ran.exists());
}

#[test]
fn p14_lua_scripts_drive_a_live_server_with_events() {
    let d = Daemon::new(None);
    let script = d.dir.join("s.lua");
    std::fs::write(
        &script,
        r#"
local r, code
hearth.on("terminal.exit", function(name, data)
  if r and data.block == r.block then code = data.code; hearth.stop() end
end)
hearth.on("terminal.exit", function() error("handler errors are reported, not fatal") end)
r = hearth.api.session_create{ command = { "sh", "-c", "sleep 0.3; echo hi; exit 4" } }
hearth.run(5000)
print("exit=" .. tostring(code) .. " arg1=" .. tostring(arg[1]))
"#,
    )
    .unwrap();
    let out = d.cli(&["lua", script.to_str().unwrap(), "x"]);
    let so = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(so.contains("exit=4"), "{so}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("handler errors are reported"));
}

// ---- P15: agent integration ---------------------------------------------------------

#[test]
fn p15_agent_setup_is_idempotent_and_reversible() {
    let d = Daemon::new(None);
    let home = d.dir.join("agents");
    let cdir = home.join("claude");
    let xdir = home.join("codex");
    std::fs::create_dir_all(&cdir).unwrap();
    std::fs::create_dir_all(&xdir).unwrap();
    let original = "{\n  \"zeta\": 1,\n  \"model\": \"x\",\n  \"hooks\": {\n    \"PreToolUse\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"mine\"\n          }\n        ]\n      }\n    ]\n  },\n  \"alpha\": true\n}\n";
    std::fs::write(cdir.join("settings.json"), original).unwrap();
    std::fs::write(xdir.join("AGENTS.md"), "# My rules\n\nBe nice.\n").unwrap();
    let args = |sub: &str| vec!["agent".to_string(), sub.to_string(), "--claude-dir".into(), cdir.display().to_string(), "--codex-dir".into(), xdir.display().to_string()];
    let run = |a: Vec<String>| d.cli(&a.iter().map(|s| s.as_str()).collect::<Vec<_>>());
    let dry = run([args("setup"), vec!["--dry-run".into()]].concat());
    assert!(String::from_utf8_lossy(&dry.stdout).contains("would update"));
    assert_eq!(std::fs::read_to_string(cdir.join("settings.json")).unwrap(), original, "dry run changes nothing");
    assert!(run(args("setup")).status.success());
    let s1 = std::fs::read_to_string(cdir.join("settings.json")).unwrap();
    let again = run(args("setup"));
    assert!(String::from_utf8_lossy(&again.stdout).contains("nothing to change"), "setup twice is idempotent");
    let v: Value = serde_json::from_str(&s1).unwrap();
    let pos: Vec<usize> = ["\"zeta\"", "\"model\"", "\"hooks\"", "\"alpha\""].iter().map(|k| s1.find(k).unwrap()).collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "unrelated keys and their order preserved:\n{s1}");
    assert_eq!(v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "mine");
    assert!(s1.contains("hearth agent context"));
    assert!(!s1.contains("hearth agent status"), "Claude reports its own status; no status hooks:\n{s1}");
    assert!(cdir.join("skills/hearth/SKILL.md").exists());
    assert!(std::fs::read_to_string(xdir.join("AGENTS.md")).unwrap().starts_with("# My rules\n\nBe nice.\n"));
    assert!(run(args("remove")).status.success());
    let after: Value = serde_json::from_str(&std::fs::read_to_string(cdir.join("settings.json")).unwrap()).unwrap();
    let before: Value = serde_json::from_str(original).unwrap();
    assert_eq!(after, before, "removal restores the original settings");
    assert!(!cdir.join("skills/hearth").exists());
    assert_eq!(std::fs::read_to_string(xdir.join("AGENTS.md")).unwrap(), "# My rules\n\nBe nice.\n");
    // The context hook reports the agent's own terminal.
    let mut cmd = Command::new(bin("hearth"));
    let o = cmd.args(["agent", "context"]).env("HEARTH_SESSION", "s9").env("HEARTH_BLOCK", "b42").output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains("block b42"));
    // Status hooks installed by 0.1.1 are taken out again by setup.
    let old = json!({"hooks": {
        "SessionStart": [{"hooks": [{"type": "command", "command": "hearth agent context"}]}],
        "Stop": [{"hooks": [{"type": "command", "command": "hearth agent status done --app claude"}, {"type": "command", "command": "mine"}]}],
        "Notification": [{"hooks": [{"type": "command", "command": "hearth agent status blocked --app claude"}]}],
    }});
    std::fs::write(cdir.join("settings.json"), serde_json::to_string_pretty(&old).unwrap()).unwrap();
    assert!(run(args("setup")).status.success());
    let up: Value = serde_json::from_str(&std::fs::read_to_string(cdir.join("settings.json")).unwrap()).unwrap();
    assert_eq!(up["hooks"]["SessionStart"].as_array().unwrap().len(), 1, "no duplicate context hook");
    assert_eq!(up["hooks"]["Stop"], json!([{"hooks": [{"type": "command", "command": "mine"}]}]), "only ours removed");
    assert!(up["hooks"].get("Notification").is_none());
}

#[test]
fn agent_setup_leaves_out_what_is_not_installed() {
    let d = Daemon::new(None);
    let (claude, codex) = (d.dir.join("a/claude"), d.dir.join("a/codex"));
    std::fs::create_dir_all(&claude).unwrap();
    let run = |more: &[&str]| d.cli(&[&["agent", "setup", "--claude-dir", claude.to_str().unwrap(), "--codex-dir", codex.to_str().unwrap()], more].concat());
    let out = run(&[]);
    assert!(out.status.success() && String::from_utf8_lossy(&out.stderr).contains("skipped codex"), "{out:?}");
    assert!(claude.join("settings.json").exists() && !codex.exists());
    let out = run(&["--agent", "codex"]);
    assert!(out.status.success() && codex.join("AGENTS.md").exists(), "{out:?}");
}

#[test]
fn agent_status_hook_reports_on_its_own_tab_and_is_silent_elsewhere() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    // Run by a hook inside a Hearth terminal: hook JSON on stdin.
    let script = format!(
        "printf '%s' '{{\"hook_event_name\":\"Notification\",\"message\":\"Claude needs your permission to use Bash\"}}' | {} agent status blocked --app claude; echo MARK-$((1+1)); sleep 600",
        bin("hearth").display()
    );
    let b = new_session(&c, sh(&script));
    wait_text(&c, &b, "MARK-2");
    let st = call(&c, "terminal.status", json!({"block": b}));
    let r = &st["records"][0];
    assert_eq!(r["state"], "blocked", "{st}");
    assert_eq!(r["app"], "claude", "{st}");
    assert_eq!(r["msg"], "Claude needs your permission to use Bash", "{st}");
    // Nothing visible was printed into the terminal.
    assert!(!call(&c, "terminal.capture", json!({"block": b}))["content"].as_str().unwrap().contains("7501"));
    // Agents run their commands without a terminal, or in one of their own.
    let state = |b: &str| call(&c, "terminal.status", json!({"block": b}))["records"][0]["state"].clone();
    let hearth = bin("hearth");
    let without = new_session(&c, sh(&format!("setsid -w {} agent status working; echo MARK-$((2+2)); sleep 600", hearth.display())));
    wait_text(&c, &without, "MARK-4");
    assert_eq!(state(&without), "working");
    let other = new_session(&c, sh(&format!("HEARTH_BLOCK={without} {} agent status done; echo MARK-$((3+3)); sleep 600", hearth.display())));
    wait_text(&c, &other, "MARK-6");
    assert_eq!((state(&without), state(&other)), (json!("done"), Value::Null));
    // With commands meant for another server, which has terminals of the same ids.
    let there = Daemon::new(None);
    let (o, _rx) = there.client();
    let mut last = String::new();
    while last != other {
        last = new_session(&o, json!(["sleep", "600"]));
    }
    let b = new_session(&c, sh(&format!("export HEARTH_BLOCK={other} HEARTH_SOCKET={}; {} agent status error; echo MARK-$((4+4)); sleep 600", there.sock.display(), hearth.display())));
    wait_text(&c, &b, "MARK-8");
    assert_eq!((state(&other), call(&o, "terminal.status", json!({"block": other}))["records"][0]["state"].clone()), (json!("error"), Value::Null));
    // Outside Hearth: no output, success, no error.
    let o = Command::new(bin("hearth")).args(["agent", "status", "done", "--app", "claude"]).env_remove("HEARTH_BLOCK").stdin(Stdio::null()).output().unwrap();
    assert!(o.status.success() && o.stdout.is_empty() && o.stderr.is_empty(), "{o:?}");
}

#[test]
fn p15_cli_inside_a_terminal_targets_its_own_block() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let hearth = bin("hearth");
    // Two sessions; the "frontmost" (focused, newest) is the other one.
    let mine = new_session(&c, json!(["sh", "-c", format!("sleep 0.5; {} send 'echo from-agent' && {} keys Enter; sleep 30", hearth.display(), hearth.display())]));
    let other = new_session(&c, json!(["sh"]));
    call(&c, "block.focus", json!({"block": other}));
    // HEARTH_SOCKET is inherited from the daemon environment.
    std::thread::sleep(Duration::from_millis(1500));
    let t_mine = call(&c, "terminal.capture", json!({"block": mine}))["content"].as_str().unwrap().to_string();
    let t_other = call(&c, "terminal.capture", json!({"block": other}))["content"].as_str().unwrap().to_string();
    assert!(t_mine.contains("from-agent"), "{t_mine}");
    assert!(!t_other.contains("from-agent"));
}

/// Terminal ids are b1, b2... on every server, so the terminal typed in is no
/// default for another one.
#[test]
fn cli_never_uses_its_own_terminals_id_on_another_server() {
    let (here, there) = (Daemon::new(None), Daemon::new(None));
    let ((c, _r1), (o, _r2)) = (here.client(), there.client());
    let mine = new_session(&c, json!(["sleep", "60"]));
    assert_eq!(new_session(&o, json!(["sleep", "60"])), mine);
    let host = format!("unix:{}", there.sock.display());
    let run = |args: &[&str]| {
        let mut cmd = Command::new(bin("hearth"));
        cmd.args(args).envs(Daemon::env_for(&here.dir)).env("HEARTH_SERVER", &here.sock).env("HEARTH_BLOCK", &mine).env("HEARTH_SESSION", "s1");
        cmd.output().unwrap().status.code()
    };
    assert_eq!(run(&["--host", &host, "kill"]), Some(2));
    assert_eq!(run(&["--host", &host, "send", "x"]), Some(2));
    assert_eq!(run(&["--host", &host, "tab"]), Some(2));
    assert!(call(&o, "block.info", json!({"block": mine}))["exit"].is_null(), "the other server's terminal still runs");
    // Its own server, by whichever name, is still the default.
    assert_eq!(run(&["--host", "local", "info"]), Some(0));
    assert_eq!(run(&["info"]), Some(0));
}

/// A phone over ssh, a program that prints without end, and Ctrl-C.
#[test]
fn cli_attach_to_a_slow_terminal_stays_close_to_the_program() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("trap : INT; echo ready; read x; yes some words to print; echo stopped-$((1+1)); exec sleep 60"));
    wait_text(&c, &b, "ready");
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["attach", "-t", &b]).envs(Daemon::env_for(&d.dir)).env_remove("HEARTH_BLOCK").env_remove("HEARTH_SERVER");
    let mut a = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut out = a.stdout.take().unwrap();
    let (tx, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // 200 kB a second.
        let (mut buf, mut last) = ([0; 4000], String::new());
        while let Ok(n @ 1..) = std::io::Read::read(&mut out, &mut buf) {
            last.push_str(&String::from_utf8_lossy(&buf[..n]));
            if last.contains("stopped-2") {
                let _ = tx.send(());
            }
            last = last.chars().skip(last.chars().count().saturating_sub(20)).collect();
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let mut keys = a.stdin.take().unwrap();
    keys.write_all(b"\r").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    let status = std::fs::read_to_string(format!("/proc/{}/status", a.id())).unwrap();
    let mb = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap().trim().trim_end_matches(" kB").parse::<u32>().unwrap() / 1024;
    keys.write_all(b"\x03").unwrap();
    let r = seen.recv_timeout(Duration::from_secs(8));
    let _ = a.kill();
    let _ = a.wait();
    assert!(r.is_ok(), "still showing old output 8 s after Ctrl-C");
    assert!(mb < 50, "{mb} MB");
}

#[test]
fn cli_attach_does_not_show_a_terminal_in_itself() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let hearth = bin("hearth");
    for target in ["", "-t $HEARTH_BLOCK"] {
        let b = new_session(&c, sh(&format!("{} attach {target}; echo ended-$?; sleep 60", hearth.display())));
        wait_text(&c, &b, "ended-2");
    }
}

/// Only the user's own server is the systemd service.
#[test]
fn cli_does_not_start_the_service_for_another_server() {
    let dir = Daemon::dir();
    let log = dir.join("called");
    write_script(&dir.join("systemctl"), &format!("echo \"$@\" >> {}; exit 1", log.display()));
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["new", "--", "sleep", "5"]).envs(Daemon::env_for(&dir)).env_remove("HEARTH_SOCKET").env_remove("HEARTH_SERVER");
    let out = cmd.env("PATH", path).env("HEARTHD", bin("hearthd")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (c, _rx) = Client::connect(&Target::Unix(dir.join("server.sock")), "cli", "t").unwrap();
    call(&c, "server.stop", json!({"force": true}));
    assert!(!log.exists(), "systemctl was called: {}", std::fs::read_to_string(&log).unwrap_or_default());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- P16: program status lifecycle ------------------------------------------------

#[test]
fn p16_osc7501_records_and_prompt_lifetime() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, json!(["bash", "--norc", "--noprofile"]));
    let send = |t: &str| call(&c, "terminal.send_text", json!({"block": b, "text": format!("{t}\r")}));
    send("printf '\\033]7501;state=working:app=deploy:msg=RGVwbG95aW5n\\033\\\\'; printf '\\033]7501;state=done:id=us/east:title=VVM=\\033\\\\'; echo S$((1+0))");
    wait_text(&c, &b, "S1\n");
    let st = call(&c, "terminal.status", json!({"block": b}));
    let recs = st["records"].as_array().unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!(st["summary"], "working");
    let east = recs.iter().find(|r| r["id"] == "us/east").unwrap();
    assert_eq!(east["app"], "deploy", "app inherited from ancestor");
    assert_eq!(east["title"], "US");
    // A shell prompt (OSC 133;A) ends working records; done survives.
    send("printf '\\033]133;A\\007'; echo S$((2+0))");
    wait_text(&c, &b, "S2\n");
    let st = call(&c, "terminal.status", json!({"block": b}));
    assert_eq!(st["records"].as_array().unwrap().len(), 1);
    assert_eq!(st["summary"], "done");
    // Malformed / oversized reports are ignored entirely.
    send(&format!("printf '\\033]7501;state=error:msg={}\\033\\\\'; printf '\\033]7501;state=bogus\\033\\\\'; echo S$((3+0))", "A".repeat(3000)));
    wait_text(&c, &b, "S3\n");
    assert_eq!(call(&c, "terminal.status", json!({"block": b}))["summary"], "done");
    // Feature detection reply comes from the server.
    // Echo goes off first: the reply can arrive before `read -s` would do it.
    send("stty -echo; printf '\\033]7501;?\\033\\\\'; IFS= read -rs -t 2 -d '\\' r; stty echo; printf '%s' \"$r\" | od -c | head -2; echo S$((4+0))");
    wait_text(&c, &b, "S4\n");
    let t = call(&c, "terminal.capture", json!({"block": b}))["content"].as_str().unwrap().to_string();
    assert!(t.contains("7   5   0   1   ;   ?"), "{t}");
}

// ---- P08/P09: hosts and tailnet identity ---------------------------------------------

fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn fake_whois(dir: &Path, login: &str) -> PathBuf {
    let p = dir.join("whois.sh");
    write_script(&p, &format!("[ \"$1\" = whois ] || exit 1\necho '{{\"UserProfile\":{{\"LoginName\":\"{login}\"}}}}'"));
    p
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn p09_tcp_identity_policy_with_stub_whois() {
    let dir = Daemon::dir();
    let who = fake_whois(&dir, "alice@example.com");
    let port = free_port();
    let cfg = format!("hearth.set{{ listen = {{ 'tcp:127.0.0.1:{port}' }}, allow = {{ 'alice@example.com' }}, whois = '{}' }}", who.display());
    // Given here too: the configs below have no `listen`, which closes it.
    let d = Daemon::start(dir, Some(&cfg), &["--no-persist", "--listen", &format!("tcp:127.0.0.1:{port}")]);
    // The daemon opens the TCP listener after the Unix socket Daemon::start waits for.
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "tcp listener did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (tcp, tcp_rx) = Client::connect(&Target::Tcp(format!("127.0.0.1:{port}")), "app", "t").unwrap();
    assert_eq!(tcp.welcome["principal"], "tailscale:alice@example.com");
    let (c, _rx) = d.client();
    // Policy change: identity no longer allowed.
    std::fs::write(d.dir.join("cfg/config.lua"), format!("hearth.set{{ allow = {{ 'bob@example.com' }}, whois = '{}' }}", who.display())).unwrap();
    call(&c, "config.reload", json!({}));
    match Client::connect(&Target::Tcp(format!("127.0.0.1:{port}")), "app", "t") {
        Err(ConnectError::Rejected(r)) => assert!(r.contains("alice@example.com"), "{r}"),
        other => panic!("expected rejection, got {:?}", other.map(|_| ())),
    }
    // Nor does the open connection stay.
    match tcp_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Incoming::Closed(why)) => assert_eq!(why, "this login is no longer allowed"),
        other => panic!("expected the end, got {other:?}"),
    }
    assert!(tcp.call("session.list", json!({})).is_err());
    // Empty allow list admits nobody.
    std::fs::write(d.dir.join("cfg/config.lua"), format!("hearth.set{{ whois = '{}' }}", who.display())).unwrap();
    call(&c, "config.reload", json!({}));
    assert!(matches!(Client::connect(&Target::Tcp(format!("127.0.0.1:{port}")), "app", "t"), Err(ConnectError::Rejected(_))));
    // Whois failure (not a tailnet peer) is a rejection.
    std::fs::write(d.dir.join("cfg/config.lua"), "hearth.set{ allow = { 'alice@example.com' }, whois = '/bin/false' }").unwrap();
    call(&c, "config.reload", json!({}));
    assert!(matches!(Client::connect(&Target::Tcp(format!("127.0.0.1:{port}")), "app", "t"), Err(ConnectError::Rejected(_))));
}

#[test]
fn p08_two_servers_route_to_the_right_host_via_proxy_transport() {
    let a = Daemon::new(None);
    let b = Daemon::new(None);
    // The ssh transport runs `hearth proxy` on the far side; exercise that
    // bridge locally with the second server's environment.
    let mut argv = vec!["env".to_string()];
    for (k, v) in Daemon::env_for(&b.dir) {
        argv.push(format!("{k}={v}"));
    }
    argv.push(bin("hearth").display().to_string());
    argv.push("proxy".into());
    let (ca, _ra) = a.client();
    let (cb, _rb) = Client::connect(&Target::Command(argv), "app", "t").unwrap();
    assert_ne!(ca.welcome["server"]["incarnation"], cb.welcome["server"]["incarnation"]);
    call(&ca, "session.create", json!({"name": "on-a"}));
    call(&cb, "session.create", json!({"name": "on-b"}));
    let la = call(&ca, "session.list", json!({}));
    let lb = call(&cb, "session.list", json!({}));
    assert_eq!(la.as_array().unwrap().len(), 1);
    assert_eq!(la[0]["name"], "on-a");
    assert_eq!(lb[0]["name"], "on-b");
}

#[test]
fn new_terminals_get_the_desktop_of_the_client_not_of_the_server() {
    let d = Daemon::new(None);
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["--json", "new", "--", "sh", "-c", "echo on-$WAYLAND_DISPLAY; echo agent-$SSH_AUTH_SOCK; sleep 60"]).envs(Daemon::env_for(&d.dir));
    let out = cmd.env("WAYLAND_DISPLAY", "wayland-now").env("SSH_AUTH_SOCK", "/run/now").output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let (c, _rx) = d.client();
    let b = v["block"].as_str().unwrap();
    wait_text(&c, b, "on-wayland-now");
    wait_text(&c, b, "agent-/run/now");
}

/// Someone on the tailnet who is not allowed in keeps many connections open.
#[test]
fn p09_refused_peers_do_not_pile_up() {
    let dir = Daemon::dir();
    let who = fake_whois(&dir, "eve@example.com");
    let port = free_port();
    let cfg = format!("hearth.set{{ listen = {{ 'tcp:127.0.0.1:{port}' }}, allow = {{ 'alice@example.com' }}, whois = '{}' }}", who.display());
    let d = Daemon::start(dir, Some(&cfg), &["--no-persist"]);
    let threads = || std::fs::read_dir(format!("/proc/{}/task", d.child.as_ref().unwrap().id())).unwrap().count();
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "tcp listener did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut held = vec![];
    let mut most = 0;
    for _ in 0..150 {
        held.push(std::net::TcpStream::connect(("127.0.0.1", port)).unwrap());
        std::thread::sleep(Duration::from_millis(8));
        most = most.max(threads());
    }
    assert!(most < 90, "{most} threads");
    // Nor do they stay for as long as they like.
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads() > 20 {
        assert!(Instant::now() < deadline, "{} threads", threads());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn p09_tcp_listeners_follow_the_config_and_wait_for_their_address() {
    let dir = Daemon::dir();
    let who = fake_whois(&dir, "alice@example.com");
    let (first, second) = (free_port(), free_port());
    // Taken when the server starts, as a tailnet address that is not up yet.
    let taken = std::net::TcpListener::bind(("127.0.0.1", first)).unwrap();
    let cfg = |port: u16| format!("hearth.set{{ listen = {{ 'tcp:127.0.0.1:{port}' }}, allow = {{ 'alice@example.com' }}, whois = '{}' }}", who.display());
    let d = Daemon::start(dir, Some(&cfg(first)), &["--no-persist"]);
    let (c, _rx) = d.client();
    let open = |port: u16| call(&c, "server.status", json!({}))["listen"] == json!([format!("tcp:127.0.0.1:{port}")]);
    let wait = |port: u16| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !open(port) {
            assert!(Instant::now() < deadline, "not listening on {port}");
            std::thread::sleep(Duration::from_millis(50));
        }
        Client::connect(&Target::Tcp(format!("127.0.0.1:{port}")), "app", "t").unwrap()
    };
    assert!(!open(first));
    drop(taken);
    let kept = wait(first);
    // Another address in the config: the old one closes, its clients stay.
    std::fs::write(d.dir.join("cfg/config.lua"), cfg(second)).unwrap();
    assert_eq!(call(&c, "config.reload", json!({}))["ok"], true);
    wait(second);
    assert!(std::net::TcpStream::connect(("127.0.0.1", first)).is_err(), "the old address is still open");
    call(&kept.0, "server.status", json!({}));
}

// ---- Persistence / recovery ------------------------------------------------------

/// `restore_text`: what was on the screen is there again after a restart.
#[test]
fn text_comes_back_after_a_restart_when_asked_for() {
    for (on, signal) in [(true, true), (true, false), (false, true)] {
        let dir = Daemon::dir();
        let config = format!("hearth.set{{ restore_text = {on} }}");
        let mut d = Daemon::start(dir.clone(), Some(&config), &[]);
        let (c, _rx) = d.client();
        let b = new_session(&c, sh("seq 1 300; printf '\\033[31mred-MARK\\033[0m\\n'; exec sleep 60"));
        let v = new_session(&c, sh("echo under-MARK; printf '\\033[?1049hin-vim-MARK\\033[?1000h'; exec sleep 60"));
        wait_text(&c, &b, "red-MARK");
        wait_text(&c, &v, "in-vim-MARK");
        if signal {
            d.stop(libc::SIGTERM);
        } else {
            call(&c, "server.stop", json!({"force": true}));
            d.stop(0);
        }
        let files = dir.join("state/text");
        assert_eq!(files.exists(), on);
        if on {
            use std::os::unix::fs::PermissionsExt;
            let f = std::fs::read_dir(&files).unwrap().next().unwrap().unwrap();
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let d = Daemon::start(dir.clone(), None, &[]);
        let (c, _rx) = d.client();
        assert!(!files.exists(), "read once, then gone");
        let mut texts: Vec<String> = vec![];
        for s in call(&c, "session.bootstrap", json!({}))["sessions"].as_array().unwrap() {
            for b in s["blocks"].as_object().unwrap().keys() {
                let r = call(&c, "terminal.capture", json!({"block": b, "format": "vt", "history": true}));
                texts.push(r["content"].as_str().unwrap().to_string());
            }
        }
        assert_eq!(texts.len(), 2);
        let all = texts.concat();
        for want in ["\r\n17\r\n", "31mred-MARK", "under-MARK", "[restored]"] {
            assert_eq!(all.contains(want), on, "{want}: {all:?}");
        }
        if on {
            // Nor does a mistake in the config lose it, however often.
            drop(c);
            let mut d = d;
            d.stop(libc::SIGTERM);
            // Its folder goes with it.
            let mut ended = vec![d];
            for config in ["hearth.set{ restore_text = true,, }", "hearth.set{ oops", "hearth.set{ restore_text = true }"] {
                let mut d = Daemon::start(dir.clone(), Some(config), &[]);
                let (c, _rx) = d.client();
                let all = call(&c, "session.bootstrap", json!({}));
                let blocks = all["sessions"].as_array().unwrap().iter().flat_map(|s| s["blocks"].as_object().unwrap().keys());
                let texts: String = blocks.map(|b| call(&c, "terminal.capture", json!({"block": b, "history": true}))["content"].to_string()).collect();
                assert!(texts.contains("red-MARK") && texts.contains("under-MARK"), "{config}: {texts}");
                // Nothing new is written while it is not known to be wanted.
                call(&c, "session.create", json!({"command": sh("echo new-MARK; exec sleep 60")}));
                std::thread::sleep(Duration::from_millis(300));
                d.stop(libc::SIGTERM);
                let saved: Vec<String> = std::fs::read_dir(&files).unwrap().map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap()).collect();
                assert_eq!(saved.iter().any(|t| t.contains("new-MARK")), config.ends_with("true }"), "{config}");
                ended.push(d);
            }
            // Turned off in a file with a mistake, then corrected: all gone.
            let mut d = Daemon::start(dir.clone(), Some("hearth.set{ restore_text = false } oops()"), &[]);
            let (c, _rx) = d.client();
            assert!(files.exists());
            std::fs::write(dir.join("cfg/config.lua"), "hearth.set{ restore_text = false }").unwrap();
            call(&c, "config.reload", json!({}));
            assert!(!files.exists());
            d.stop(libc::SIGTERM);
            assert!(!files.exists());
            ended.push(d);
            // Corrected without a reload before the stop.
            let mut d = Daemon::start(dir.clone(), Some("hearth.set{ restore_text = true"), &[]);
            let (c, _rx) = d.client();
            let b = new_session(&c, sh("echo last-MARK; exec sleep 60"));
            wait_text(&c, &b, "last-MARK");
            std::fs::write(dir.join("cfg/config.lua"), "hearth.set{ restore_text = true }").unwrap();
            d.stop(libc::SIGTERM);
            assert!(std::fs::read_dir(&files).unwrap().any(|f| std::fs::read_to_string(f.unwrap().path()).unwrap().contains("last-MARK")));
            ended.push(d);
        }
        // The program is gone, its screen and mouse mode too.
        assert!(!all.contains("in-vim-MARK") && !all.contains("?1000h"), "{all:?}");
    }
}

#[test]
fn a_stopping_server_answers_and_says_goodbye() {
    let mut d = Daemon::new(None);
    let (c, _rx) = d.client();
    let (_other, rx) = d.client();
    assert!(c.call("server.stop", json!({"force": true})).is_ok());
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("no goodbye") {
            Incoming::Closed(why) => break assert_eq!(why, "the server stopped"),
            _ => continue,
        }
    }
    d.stop(0);
}

#[test]
fn saved_state_holds_no_command_arguments() {
    let dir = Daemon::dir();
    let mut d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("printf '\\033]0;title-SECRET-tok-1\\007'; echo ready; sleep 60 # SECRET-tok-1"));
    wait_text(&c, &b, "ready");
    let saved = |f: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join(f).exists() {
            assert!(Instant::now() < deadline, "{f} never written");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    saved("state/state.json");
    // A second save, so state.prev.json is one of ours too.
    call(&c, "session.create", json!({"name": "two"}));
    saved("state/state.prev.json");
    drop(c);
    d.stop(libc::SIGTERM);
    for f in ["state/state.json", "state/state.prev.json"] {
        let text = std::fs::read_to_string(dir.join(f)).unwrap();
        assert!(!text.contains("SECRET-tok-1"), "{f}: {text}");
    }
}

#[test]
fn layout_restores_after_server_stop_with_new_processes() {
    let dir = Daemon::dir();
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    let v = call(&c, "session.create", json!({"name": "keep", "cwd": work}));
    let b1 = v["block"].as_str().unwrap().to_string();
    call(&c, "block.split", json!({"block": b1, "direction": "down", "cwd": work}));
    let old_pid = call(&c, "block.info", json!({"block": b1}))["pid"].clone();
    std::thread::sleep(Duration::from_millis(800));
    drop(c);
    d.stop(libc::SIGTERM);
    assert!(dir.join("state/state.json").exists());
    let d2 = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d2.client();
    let view = call(&c, "session.view", json!({"session": "keep"}));
    assert_eq!(view["id"], v["session"]);
    assert_eq!(view["windows"][0]["id"], v["window"]);
    let blocks = view["blocks"].as_object().unwrap();
    assert_eq!(blocks.len(), 2);
    for (id, info) in blocks {
        assert_ne!(id, &b1, "restored terminals are new blocks");
        assert_ne!(info["pid"], old_pid);
        assert!(info["restored_from"].is_string(), "labelled as restored: {info}");
        assert_eq!(info["cwd"]["process"].as_str(), Some(work.to_str().unwrap()));
    }
    drop(d2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Starts a session, stops the server after `then`, and returns the directory.
fn saved_layout(then: impl Fn(&Client, &str, &Path)) -> PathBuf {
    let dir = Daemon::dir();
    let mut d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let b = call(&c, "session.create", json!({"name": "keep", "cwd": work, "command": ["sh"]}))["block"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("state/state.json").exists() {
        assert!(Instant::now() < deadline, "never saved");
        std::thread::sleep(Duration::from_millis(50));
    }
    then(&c, &b, &work);
    drop(c);
    d.stop(libc::SIGTERM);
    // Dropping it would remove the directory.
    std::mem::forget(d);
    dir
}

#[test]
fn a_viewer_gets_the_whole_of_a_long_history() {
    let d = Daemon::new(Some("hearth.set{ history = 50000 }"));
    let (c, rx) = d.client();
    let b = call(&c, "session.create", json!({"cols": 120, "rows": 30, "command": sh("seq -f 'line %.0f of a build log with a hundred characters or so, which is what compilers and tests like to print.' 1 50000; echo all-there; sleep 60")}))["block"].as_str().unwrap().to_string();
    wait_text(&c, &b, "all-there");
    let sub = call(&c, "terminal.attach", json!({"block": b, "cols": 120, "rows": 30}))["sub"].as_u64().unwrap() as u32;
    let bytes = loop {
        match rx.recv_timeout(Duration::from_secs(10)).expect("no snapshot") {
            Incoming::Snapshot { sub: s, bytes, .. } if s == sub => break bytes,
            _ => {}
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("line 1 of") && text.contains("line 50000 of"), "{} bytes, from {:?}", bytes.len(), &text[..300]);
}

#[test]
fn a_damaged_layout_is_put_aside_and_the_one_before_used() {
    let dir = saved_layout(|_, _, _| {});
    let file = |f: &str| dir.join("state").join(f);
    std::fs::copy(file("state.json"), file("state.prev.json")).unwrap();
    std::fs::write(file("state.json"), "{\"schema\": 1, \"sess").unwrap();
    // Nor is it lost when the server ends before it could save.
    std::fs::create_dir(file("state.json.tmp")).unwrap();
    let mut d = Daemon::start(dir.clone(), None, &[]);
    call(&d.client().0, "session.view", json!({"session": "keep"}));
    d.child.as_mut().unwrap().kill().unwrap();
    d.child.as_mut().unwrap().wait().unwrap();
    std::mem::forget(d);
    std::fs::remove_dir(file("state.json.tmp")).unwrap();
    let d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    call(&c, "session.view", json!({"session": "keep"}));
    let status = call(&c, "server.status", json!({}));
    assert_eq!((&status["persist"], &status["save_error"]), (&json!(true), &Value::Null));
    assert_eq!(std::fs::read_to_string(file("state.json.bad")).unwrap(), "{\"schema\": 1, \"sess");
    // Saving goes on.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !file("state.json").exists() {
        assert!(Instant::now() < deadline, "not saved again");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn server_status_says_that_the_layout_cannot_be_saved() {
    let dir = Daemon::dir();
    std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("state")).unwrap();
    let d = Daemon::start(dir, None, &[]);
    let (_c, _rx) = d.client();
    // Seen at the first save.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let out = String::from_utf8(d.cli(&["server", "status"]).stdout).unwrap();
        if out.contains("the layout is not saved: ") && out.contains("is a link") {
            break;
        }
        assert!(Instant::now() < deadline, "{out}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_directory_change_the_shell_does_not_report_is_saved() {
    let dir = saved_layout(|c, b, work| {
        std::fs::create_dir(work.join("deeper")).unwrap();
        call(c, "terminal.send_text", json!({"block": b, "text": "cd deeper && echo mo''ved\r"}));
        wait_text(c, b, "moved");
    });
    let saved = std::fs::read_to_string(dir.join("state/state.json")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(saved.contains("/work/deeper\""), "{saved}");
}

#[test]
fn a_directory_that_cannot_be_entered_does_not_lose_the_session() {
    use std::os::unix::fs::PermissionsExt;
    let dir = saved_layout(|_, _, _| {});
    let mode = |m| std::fs::set_permissions(dir.join("work"), std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let d = Daemon::start(dir.clone(), None, &[]);
    mode(0o700);
    let (c, _rx) = d.client();
    let view = call(&c, "session.view", json!({"session": "keep"}));
    assert_eq!(view["blocks"].as_object().unwrap().len(), 1);
    assert_eq!(call(&c, "server.status", json!({}))["blocks"], 1);
}

/// A disk that is there later than the server.
#[test]
fn a_directory_missing_at_one_start_is_not_forgotten() {
    let dir = saved_layout(|_, _, _| {});
    let (work, away) = (dir.join("work"), dir.join("away"));
    let saved = || std::fs::read_to_string(dir.join("state/state.json")).unwrap().contains("/work\"");
    assert!(saved());
    std::fs::rename(&work, &away).unwrap();
    // The shell's own start file may go somewhere too.
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("home/.bash_profile"), "cd /\n").unwrap();
    let start = || {
        let mut child = Command::new(bin("hearthd")).envs(Daemon::env_for(&dir)).env("HOME", dir.join("home")).env("SHELL", "/bin/bash").stderr(Stdio::null()).spawn().unwrap();
        // Longer than it takes to save.
        std::thread::sleep(Duration::from_millis(2500));
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let _ = child.wait();
    };
    start();
    assert!(saved(), "after a start without it");
    std::fs::rename(&away, &work).unwrap();
    // One that is given another name while its shell is in it goes along.
    let mut child = Command::new(bin("hearthd")).envs(Daemon::env_for(&dir)).stderr(Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    std::fs::rename(&work, &away).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let _ = child.wait();
    let text = std::fs::read_to_string(dir.join("state/state.json")).unwrap();
    assert!(text.contains("/away\""), "{text}");
    std::fs::write(dir.join("state/state.json"), text.replace("/away\"", "/work\"")).unwrap();
    std::fs::rename(&away, &work).unwrap();
    let d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    let b = call(&c, "session.view", json!({"session": "keep"}))["blocks"].as_object().unwrap().keys().next().unwrap().clone();
    call(&c, "terminal.send_text", json!({"block": b, "text": "echo \"in $(basename $PWD).\"\r"}));
    wait_text(&c, &b, "in work.");
    // Once it is used, where it is now counts.
    call(&c, "terminal.send_text", json!({"block": b, "text": "cd / && echo mo''ved\r"}));
    wait_text(&c, &b, "moved");
    let deadline = Instant::now() + Duration::from_secs(8);
    while saved() {
        assert!(Instant::now() < deadline, "the new directory is not saved");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_directory_reached_through_a_link_keeps_its_name() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    std::fs::create_dir_all(d.dir.join("real/deep")).unwrap();
    std::os::unix::fs::symlink(d.dir.join("real"), d.dir.join("link")).unwrap();
    let b = call(&c, "session.create", json!({"cwd": d.dir.join("link/deep")}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.send_text", json!({"block": b, "text": "cd .. && echo \"in $(basename $PWD).\"\r"}));
    wait_text(&c, &b, "in link.");
    // Without what is of no use in a name.
    for (cwd, name) in [("link/", "[link]"), ("link//deep/.", "[deep]"), ("link/deep/..", "[real]")] {
        let b = call(&c, "session.create", json!({"cwd": format!("{}/{cwd}", d.dir.display())}))["block"].as_str().unwrap().to_string();
        call(&c, "terminal.send_text", json!({"block": b, "text": "echo \"[${PWD##*/}]\"\r"}));
        wait_text(&c, &b, name);
    }
}

#[test]
fn a_terminal_opens_without_the_shell_or_home_that_is_set() {
    let dir = Daemon::dir();
    let missing = dir.join("missing").display().to_string();
    let d = Daemon::start_with(dir, None, &[], &[("SHELL", &missing), ("HOME", &missing)]);
    let (c, _rx) = d.client();
    let b = call(&c, "session.create", json!({}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.send_text", json!({"block": b, "text": "echo \"in $PWD, $(test -x \"$SHELL\" && echo us''able)\"\r"}));
    wait_text(&c, &b, "in /, usable");
}

#[test]
fn a_layout_is_not_overwritten_when_no_shell_starts() {
    use std::os::unix::fs::PermissionsExt;
    let dir = saved_layout(|_, _, _| {});
    // There and executable, but it cannot run.
    let shell = dir.join("broken-shell");
    std::fs::write(&shell, "#!/no/such/interpreter\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = std::fs::read_to_string(dir.join("state/state.json")).unwrap();
    let mut child = Command::new(bin("hearthd")).envs(Daemon::env_for(&dir)).env("SHELL", &shell).stderr(Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let _ = child.wait();
    let after = std::fs::read_to_string(dir.join("state/state.json")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(before, after);
}

#[test]
fn a_layout_is_kept_when_the_restored_shells_end_at_once() {
    use std::os::unix::fs::PermissionsExt;
    let dir = saved_layout(|c, b, _| {
        call(c, "block.split", json!({"block": b, "direction": "right"}));
        call(c, "session.create", json!({"name": "other"}));
    });
    // It asks the terminal something first, as prompts do: the answer is not
    // someone typing. Nor is the report of a window that has the focus.
    let shell = dir.join("ending-shell");
    std::fs::write(&shell, "#!/bin/sh\nprintf '\\033[6n'; sleep 1\necho my-bashrc: line 3: oops\nexit 1\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    fn leaves(n: &Value, out: &mut Vec<String>) {
        match n {
            Value::Object(m) => m.iter().for_each(|(k, v)| match v.as_str() {
                Some(b) if k == "block" => out.push(b.to_string()),
                _ => leaves(v, out),
            }),
            Value::Array(a) => a.iter().for_each(|v| leaves(v, out)),
            _ => {}
        }
    }
    // The terminals of each session, in the order of the sessions.
    let panes = |c: &Client| -> Vec<Vec<String>> {
        let all = call(c, "session.bootstrap", json!({"subscribe": false}));
        all["sessions"].as_array().unwrap().iter().map(|s| {
            let mut found = vec![];
            s["windows"].as_array().unwrap().iter().for_each(|w| leaves(&w["layout"], &mut found));
            found
        }).collect()
    };
    let counts = |c: &Client| panes(c).iter().map(Vec::len).collect::<Vec<_>>();
    // Twice: the second start reads what the first one saved.
    for _ in 0..2 {
        let mut d = Daemon::start_with(dir.clone(), None, &[], &[("SHELL", shell.to_str().unwrap())]);
        let (c, _rx) = d.client();
        for b in panes(&c).concat() {
            call(&c, "terminal.send_text", json!({"block": b, "text": "\u{1b}[I"}));
        }
        std::thread::sleep(Duration::from_millis(3000));
        assert_eq!(counts(&c), [2, 1]);
        let b = panes(&c)[0][0].clone();
        assert!(call(&c, "terminal.capture", json!({"block": b}))["content"].as_str().unwrap().contains("oops"));
        drop(c);
        d.stop(libc::SIGTERM);
        std::mem::forget(d);
    }
    // With the mistake put right all is back, in its directory, and a shell
    // that someone ends goes as always.
    let d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    assert_eq!(counts(&c), [2, 1]);
    let b = panes(&c)[0][0].clone();
    assert_eq!(call(&c, "block.info", json!({"block": b}))["cwd"]["process"], dir.join("work").to_str().unwrap());
    call(&c, "terminal.send_text", json!({"block": b, "text": "exit\r"}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while counts(&c) != [1, 1] {
        assert!(Instant::now() < deadline, "still there after exit");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_command_does_not_run_in_another_directory_than_the_one_given() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let ran = d.dir.join("ran");
    let cmd = sh(&format!("pwd >> '{}'; echo ran; sleep 60", ran.display()));
    for bad in ["project", "/no/such/dir", "~/no-such-dir-of-hearth"] {
        let e = c.call("session.create", json!({"cwd": bad, "command": cmd})).unwrap_err();
        assert!(e.message.contains("is not a directory"), "{bad}: {}", e.message);
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(!ran.exists(), "it ran all the same");
    // A shell starts at home instead: the directory of a pane may be gone, or
    // be that of a root shell.
    let shut = d.dir.join("shut");
    std::fs::create_dir(&shut).unwrap();
    std::fs::set_permissions(&shut, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    for dir in ["/no/such/dir", shut.to_str().unwrap()] {
        call(&c, "session.create", json!({"cwd": dir}));
    }
    assert!(c.call("session.create", json!({"cwd": shut, "command": cmd})).unwrap_err().message.contains("can be entered"));
    std::fs::set_permissions(&shut, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    // Typed in a directory that is gone.
    let cli = format!("cd '{0}' && rmdir '{0}' && exec '{1}' run -- true", shut.display(), bin("hearth").display());
    let out = Command::new("sh").args(["-c", &cli]).env_remove("HEARTH_BLOCK").env_remove("HEARTH_SESSION").envs(Daemon::env_for(&d.dir)).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("typed in"), "{out:?}");
    drop(c);
    drop(d);
    let dir = Daemon::dir();
    std::fs::create_dir_all(dir.join("home/project")).unwrap();
    let home = dir.join("home");
    let d = Daemon::start_with(dir, None, &["--no-persist"], &[("HOME", home.to_str().unwrap())]);
    let (c, _rx) = d.client();
    let b = new_session_in(&c, "~/project", sh("pwd; sleep 60"));
    wait_text(&c, &b, "home/project");
}

#[test]
fn what_a_program_says_as_it_ends_comes_before_its_end() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    call(&c, "events.subscribe", json!({}));
    for _ in 0..30 {
        let b = call(&c, "terminal.run", json!({"placement": "session", "close_on_exit": true, "command": sh("printf '\\033]9;one\\007'; printf '\\033]9;built\\007'")}))["block"].clone();
        let mut said = vec![];
        loop {
            let Ok(Incoming::Event(v)) = rx.recv_timeout(Duration::from_secs(5)) else { panic!("no event") };
            if v["data"]["block"] != b {
                continue;
            }
            match v["event"].as_str() {
                Some("terminal.notify") => said.push(v["data"]["body"].clone()),
                Some("terminal.exit") => break,
                _ => {}
            }
        }
        assert_eq!(said, ["one", "built"]);
    }
    // A question asked with the last breath waits for nobody.
    for _ in 0..30 {
        let b = new_session(&c, sh("printf '\\033]7501;state=blocked\\033\\\\'"));
        call(&c, "terminal.wait", json!({"block": b, "timeout_ms": 5000}));
        std::thread::sleep(Duration::from_millis(20));
        assert_ne!(call(&c, "terminal.status", json!({"block": b}))["summary"], "blocked");
    }
}

#[test]
fn the_directory_of_a_shell_that_has_ended_is_forgotten() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    // The outer shell never reports one, the inner one does at its prompt.
    let inner = "bash --norc --noprofile -ic 'cd /usr; printf \"\\033]7;file://\"$(cat /proc/sys/kernel/hostname)\"/usr\\007\"; echo in-$((1+1)); read x'";
    let b = call(&c, "session.create", json!({"cwd": "/", "command": ["bash", "--norc", "--noprofile", "-i"]}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.send_text", json!({"block": b, "text": format!("{inner}\r")}));
    wait_text(&c, &b, "in-2");
    let cwd = || call(&c, "block.info", json!({"block": b}))["cwd"].clone();
    assert_eq!(cwd(), json!({"reported": "/usr", "process": "/usr"}));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    call(&c, "terminal.send_text", json!({"block": b, "text": "cd /etc; echo out-$((1+2))\r"}));
    wait_text(&c, &b, "out-3");
    assert_eq!(cwd(), json!({"reported": null, "process": "/etc"}));
}

/// An action can stop the server, also when the file it came from has a
/// mistake by now, which the stop looks at once more.
#[test]
fn an_action_stops_a_server_with_a_mistake_in_its_config() {
    let mut d = Daemon::new(Some("hearth.action{ name = 'bye', run = function() hearth.call('server.stop', { force = true }) end }"));
    let (c, _rx) = d.client();
    std::fs::write(d.dir.join("cfg/config.lua"), "oops(").unwrap();
    assert_eq!(call(&c, "config.reload", json!({}))["ok"], false);
    std::thread::spawn(move || c.call("action.run", json!({"name": "bye"})));
    let end = Instant::now() + Duration::from_secs(8);
    while d.child.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "still there");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `cd proj && vim`: the shell reports the new directory at its next prompt.
#[test]
fn a_directory_the_shell_has_left_is_not_reported() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let report = "printf \"\\033]7;file://$(cat /proc/sys/kernel/hostname)/usr\\007\"";
    let b = new_session(&c, sh(&format!("cd /usr; {report}; echo at-usr; read x; cd /etc; echo at-etc; sleep 60")));
    let cwd = || call(&c, "block.info", json!({"block": b}))["cwd"].clone();
    wait_text(&c, &b, "at-usr");
    assert_eq!(cwd(), json!({"reported": "/usr", "process": "/usr"}));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    wait_text(&c, &b, "at-etc");
    assert_eq!(cwd(), json!({"reported": null, "process": "/etc"}));
    // A link keeps the name it was entered by.
    let link = d.dir.join("link");
    std::os::unix::fs::symlink("/usr/share", &link).unwrap();
    let b = new_session(&c, sh(&format!("cd '{0}'; printf \"\\033]7;file://$(cat /proc/sys/kernel/hostname){0}\\007\"; echo linked; sleep 60", link.display())));
    wait_text(&c, &b, "linked");
    assert_eq!(call(&c, "block.info", json!({"block": b}))["cwd"], json!({"reported": link, "process": "/usr/share"}));
    // Renamed under a shell that goes on reporting the old name.
    let (old, new) = (d.dir.join("old"), d.dir.join("new"));
    std::fs::create_dir(&old).unwrap();
    let report = format!("printf \"\\033]7;file://$(cat /proc/sys/kernel/hostname){}\\007\"", old.display());
    let b = new_session(&c, sh(&format!("cd '{0}'; {report}; mv '{0}' '{1}'; {report}; echo renamed; sleep 60", old.display(), new.display())));
    wait_text(&c, &b, "renamed");
    assert_eq!(call(&c, "block.info", json!({"block": b}))["cwd"], json!({"reported": null, "process": new}));
}

#[test]
fn a_session_without_a_name_gets_one() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let s = call(&c, "session.create", json!({"name": "work", "command": ["cat"]}))["session"].clone();
    for blank in ["", "   "] {
        let new = call(&c, "session.create", json!({"name": blank, "command": ["cat"]}))["session"].clone();
        assert_eq!(call(&c, "session.bootstrap", json!({}))["sessions"][1]["name"], "session 1");
        call(&c, "session.close", json!({"session": new}));
        call(&c, "session.rename", json!({"session": s, "name": blank}));
        assert_eq!(call(&c, "session.bootstrap", json!({}))["sessions"][0]["name"], "session 1");
        call(&c, "session.rename", json!({"session": s, "name": "work"}));
    }
}

#[test]
fn a_low_limit_on_open_files_is_no_limit_on_terminals() {
    let dir = Daemon::dir();
    let server = format!("ulimit -Sn 100; exec '{}' --no-persist", bin("hearthd").display());
    let child = Command::new("bash").args(["-c", &server]).envs(Daemon::env_for(&dir)).stderr(Stdio::null()).spawn().unwrap();
    let d = Daemon { child: Some(child), sock: dir.join("s.sock"), dir };
    let deadline = Instant::now() + Duration::from_secs(10);
    let c = loop {
        if let Ok((c, _rx)) = Client::connect(&Target::Unix(d.sock.clone()), "app", "e2e") {
            break c;
        }
        assert!(Instant::now() < deadline, "no server");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut last = String::new();
    for _ in 0..30 {
        last = new_session(&c, sh("echo limit $(ulimit -Sn).; sleep 60"));
    }
    // Programs get the limit the server was started with.
    wait_text(&c, &last, "limit 100.");
}

#[test]
fn a_failed_save_is_tried_again() {
    let dir = Daemon::dir();
    let d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    let log = || std::fs::read_to_string(dir.join("daemon.log")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !dir.join("state/state.json").exists() {
        assert!(Instant::now() < deadline, "never saved");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A file where the state directory belongs.
    std::fs::rename(dir.join("state"), dir.join("aside")).unwrap();
    std::fs::write(dir.join("state"), "").unwrap();
    call(&c, "session.create", json!({"name": "later"}));
    while !log().contains("cannot save state") {
        assert!(Instant::now() < deadline, "the save did not fail");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The new shell settles, so nothing else asks for a save.
    std::thread::sleep(Duration::from_secs(3));
    std::fs::remove_file(dir.join("state")).unwrap();
    while !dir.join("state/state.json").exists() {
        assert!(Instant::now() < deadline, "not saved once it was possible again");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn newer_state_schema_is_left_untouched() {
    let dir = Daemon::dir();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let future = r#"{"schema": 99, "future": true}"#;
    std::fs::write(dir.join("state/state.json"), future).unwrap();
    let d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    call(&c, "session.create", json!({}));
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(std::fs::read_to_string(dir.join("state/state.json")).unwrap(), future);
    assert_eq!(call(&c, "server.status", json!({}))["persist"], false);
    assert!(std::fs::read_to_string(dir.join("daemon.log")).unwrap().contains("newer"));
}

// ---- Local security ---------------------------------------------------------------------

#[test]
fn socket_and_runtime_dir_are_private() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let d = Daemon::new(None);
    let m = std::fs::metadata(&d.sock).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&d.dir).unwrap().mode() & 0o077, 0, "runtime dir is 0700");
    // A second server refuses to steal a live socket.
    let mut cmd = Command::new(bin("hearthd"));
    let out = cmd.envs(Daemon::env_for(&d.dir)).arg("--no-persist").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already running"));
    // A non-socket at the socket path is not treated as a server.
    let fake = d.dir.join("fake.sock");
    std::fs::File::create(&fake).unwrap().write_all(b"x").unwrap();
    assert!(matches!(Client::connect(&Target::Unix(fake), "app", "t"), Err(ConnectError::Rejected(_))));
}

#[test]
fn server_stop_ends_programs_but_keeps_the_layout() {
    let dir = Daemon::dir();
    let mut d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    let v = call(&c, "session.create", json!({"name": "kept"}));
    let b = v["block"].as_str().unwrap().to_string();
    let pid = call(&c, "block.info", json!({"block": b}))["pid"].as_i64().unwrap() as i32;
    assert!(c.call("server.stop", json!({})).is_err(), "refuses without force while terminals run");
    call(&c, "server.stop", json!({"force": true}));
    let status = d.child.take().unwrap().wait().unwrap();
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "program {pid} outlived the server");
        std::thread::sleep(Duration::from_millis(50));
    }
    let d2 = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d2.client();
    let view = call(&c, "session.view", json!({"session": "kept"}));
    assert_eq!(view["id"], v["session"]);
    assert_eq!(view["blocks"].as_object().unwrap().len(), 1);
    drop(d2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The server saves by itself every moment. When the disk is slow just then, a
/// stop must still keep the newest layout.
#[test]
fn a_stop_during_a_slow_save_keeps_the_newest_layout() {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let dir = Daemon::dir();
    let state = dir.join("state");
    std::fs::create_dir(&state).unwrap();
    // The first save waits until the other end of this pipe is opened.
    let pipe = state.join("state.json.tmp");
    let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let mut d = Daemon::start(dir.clone(), None, &[]);
    let (c, _rx) = d.client();
    std::thread::sleep(Duration::from_millis(600));
    call(&c, "session.create", json!({"name": "kept"}));
    std::thread::scope(|t| {
        t.spawn(|| call(&c, "server.stop", json!({"force": true})));
        std::thread::sleep(Duration::from_millis(300));
        // Gone before the first save goes on, so that the next one makes a file.
        let end = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(&pipe).unwrap();
        std::fs::remove_file(&pipe).unwrap();
        let end = std::fs::File::open(format!("/proc/self/fd/{}", end.as_raw_fd())).unwrap();
        std::io::copy(&mut std::io::BufReader::new(end), &mut std::io::sink()).unwrap();
    });
    d.child.take().unwrap().wait().unwrap();
    let saved = std::fs::read_to_string(state.join("state.json")).unwrap_or_default();
    assert!(saved.contains("kept"), "{saved:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_crashing_terminal_that_ignores_sighup_is_still_killed_and_waitable() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    call(&c, "events.subscribe", json!({}));
    let bad = new_session(&c, sh("trap '' HUP; sleep 0.3; echo HEARTH-TEST-PANIC-$((6+1))f3a; exec sleep 600"));
    let bad_pid = call(&c, "block.info", json!({"block": bad}))["pid"].as_i64().unwrap() as i32;
    // A waiter that is already blocked when the reader panics must still get an answer.
    let (c2, _rx2) = d.client();
    let (tx, waited) = std::sync::mpsc::channel();
    let b2 = bad.clone();
    std::thread::spawn(move || {
        let _ = tx.send(c2.call("terminal.wait", json!({"block": b2, "timeout_ms": 30000})).is_ok());
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut failed = false;
    while !failed {
        assert!(Instant::now() < deadline, "no terminal.failed event");
        if let Ok(Incoming::Event(v)) = rx.recv_timeout(Duration::from_millis(200)) {
            failed = v["event"] == "terminal.failed" && v["data"]["block"] == bad.as_str();
        }
    }
    // SIGHUP is ignored, so only the SIGKILL that follows 3 s later ends it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::kill(bad_pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "program that ignores SIGHUP was never killed");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(waited.recv_timeout(Duration::from_secs(10)), Ok(true), "terminal.wait never answered");
}

#[test]
fn a_crashing_terminal_leaves_the_others_running() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    call(&c, "events.subscribe", json!({}));
    let bad = new_session(&c, sh("sleep 0.3; echo HEARTH-TEST-PANIC-$((6+1))f3a; sleep 600"));
    let good = new_session(&c, json!(["sh"]));
    let good_pid = call(&c, "block.info", json!({"block": good}))["pid"].clone();
    // The bad block's reader panics while holding its lock; only it closes.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut failed = false;
    while !failed {
        assert!(Instant::now() < deadline, "no terminal.failed event");
        if let Ok(Incoming::Event(v)) = rx.recv_timeout(Duration::from_millis(200)) {
            failed = v["event"] == "terminal.failed" && v["data"]["block"] == bad.as_str();
        }
    }
    let bad_pid = call(&c, "block.info", json!({"block": bad}))["pid"].as_i64().unwrap() as i32;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let info = call(&c, "block.info", json!({"block": bad}));
        if info["running"] == false && info["location"].is_null() && unsafe { libc::kill(bad_pid, 0) } != 0 {
            break;
        }
        assert!(Instant::now() < deadline, "failed block was not closed: {info}");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Everything else still works, including locks the panic touched.
    assert_eq!(call(&c, "block.info", json!({"block": good}))["pid"], good_pid);
    call(&c, "terminal.send_text", json!({"block": good, "text": "echo alive-$((40+2))\r"}));
    wait_text(&c, &good, "alive-42");
    let (c2, _rx2) = d.client();
    assert_eq!(call(&c2, "session.list", json!({})).as_array().unwrap().len(), 1);
}

/// Servers that start together must not each take the socket for a stale one.
#[test]
fn a_starting_server_waits_for_the_socket_lock() {
    use std::os::fd::AsRawFd;
    let dir = Daemon::dir();
    let lock = std::fs::File::create(dir.join("s.sock.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut starting = Command::new(bin("hearthd")).envs(Daemon::env_for(&dir)).arg("--no-persist").stderr(Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let early = dir.join("s.sock").exists();
    drop(lock);
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::os::unix::net::UnixStream::connect(dir.join("s.sock")).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let up = Client::connect(&Target::Unix(dir.join("s.sock")), "cli", "t").is_ok();
    unsafe { libc::kill(starting.id() as i32, libc::SIGTERM) };
    let _ = starting.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!early, "bound the socket while another server held the lock");
    assert!(up, "never started once the lock was free");
}

#[test]
fn color_queries_answer_with_the_theme_or_what_the_program_set() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    call(&c, "client.set", json!({"foreground": "#102030", "background": "#fffefd"}));
    // Asks, sets its own background, asks again; the replies come as input.
    let ask = "stty raw -echo; printf '\\033]11;?\\033\\\\'; head -c 24 | tr -d '\\033'; echo; ";
    let set = "printf '\\033]11;#010203\\033\\\\'; ";
    let b = new_session(&c, sh(&format!("{ask}{set}{ask}echo end; sleep 60")));
    wait_text(&c, &b, "end");
    let text = call(&c, "terminal.capture", json!({"block": b, "join": true}))["content"].as_str().unwrap().to_string();
    let (first, second) = (text.find("ffff/fefe/fdfd"), text.find("0101/0202/0303"));
    assert!(first.is_some() && second > first, "{text}");
    for bad in [json!({"background": "#ffffff"}), json!({"foreground": "white", "background": "#ffffff"})] {
        assert_eq!(c.call("client.set", bad).unwrap_err().code, "invalid_params");
    }
}

#[test]
fn a_wait_ends_when_its_client_leaves() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("sleep 3600"));
    let pid = d.child.as_ref().unwrap().id();
    let threads = || std::fs::read_dir(format!("/proc/{pid}/task")).unwrap().count();
    let before = threads();
    let (gone, _rx2) = d.client();
    let _a = gone.call_async("terminal.wait_text", json!({"block": b, "text": "never shown"}));
    let _b = gone.call_async("terminal.wait", json!({"block": b}));
    // Answered in order after the two waits were started.
    call(&gone, "server.version", json!({}));
    assert!(threads() >= before + 2);
    drop(gone);
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads() > before {
        assert!(Instant::now() < deadline, "{} threads, was {before}: still waiting for a client that left", threads());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn wait_text_finds_a_line_that_wraps_and_huge_sizes_are_capped() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("printf '%055d-wrapped-words' 0; sleep 60"));
    wait_text(&c, &b, "0-wrapped-words");
    call(&c, "terminal.set_size", json!({"block": b, "cols": 65616, "rows": 65560}));
    let i = call(&c, "block.info", json!({"block": b}));
    assert_eq!((i["cols"].as_u64(), i["rows"].as_u64()), (Some(1000), Some(500)));
}

/// A terminal reports by itself that it has the keyboard, and where the mouse
/// is. Two of them would take the size from each other for ever.
#[test]
fn a_report_nobody_typed_does_not_take_the_size() {
    let d = Daemon::new(None);
    let ((c, _rx), (o, _rx2)) = (d.client(), d.client());
    let b = new_session(&c, sh("stty raw -echo; echo ready; exec cat -v"));
    wait_text(&c, &b, "ready");
    let attach = |c: &Client| call(c, "terminal.attach", json!({"block": b, "cols": 80, "rows": 24}))["sub"].as_u64().unwrap() as u32;
    let (mine, others) = (attach(&c), attach(&o));
    let owner = || call(&c, "block.info", json!({"block": b}))["owner"].clone();
    c.send_input(mine, 1, b"a").unwrap();
    wait_text(&c, &b, "a");
    let me = owner();
    o.send_input(others, 1, b"\x1b[I").unwrap();
    wait_text(&c, &b, "^[[I");
    assert_eq!(owner(), me);
    for (i, (moved, seen)) in [(&b"\x1b[<35;4;5M"[..], "^[[<35;4;5M"), (b"\x1b[<39;6;7M", "^[[<39;6;7M"), (b"\x1b[MC%&", "^[[MC%&")].into_iter().enumerate() {
        o.send_input(others, 2 + i as u64, moved).unwrap();
        wait_text(&c, &b, seen);
        assert_eq!(owner(), me, "{seen}");
    }
    // A click does, as a key.
    o.send_input(others, 5, b"\x1b[<0;8;9M").unwrap();
    wait_text(&c, &b, "^[[<0;8;9M");
    let them = owner();
    assert_ne!(them, me);
    c.send_input(mine, 2, b"b").unwrap();
    wait_text(&c, &b, "^[[<0;8;9Mb");
    assert_eq!(owner(), me);
}

/// Text that a flood takes off the screen at once was there all the same. What
/// was there before the call was not waited for.
#[test]
fn wait_text_finds_what_scrolls_away() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("echo old-MARK; seq 1 100; for i in 1 2 3 4 5 6; do read x; echo Listening-$i; seq 1 200; done; read x"));
    wait_text(&c, &b, "100");
    let late = c.call("terminal.wait_text", json!({"block": b, "text": "old-MARK", "timeout_ms": 300}));
    assert_eq!(late.unwrap_err().code, "timeout");
    // `clear` takes the scrollback along.
    for lines in [60, 300] {
        let v = new_session(&c, sh(&format!("seq 1 200; read x; printf '\\033[H\\033[2J\\033[3J'; echo cleared-MARK; seq 1 {lines}; read x")));
        wait_text(&c, &v, "200");
        let (c2, _rx2) = d.client();
        let v2 = v.clone();
        let waits = std::thread::spawn(move || c2.call("terminal.wait_text", json!({"block": v2, "text": "cleared-MARK", "timeout_ms": 3000})));
        std::thread::sleep(Duration::from_millis(200));
        call(&c, "terminal.send_text", json!({"block": v, "text": "\r"}));
        waits.join().unwrap().unwrap();
    }
    // Nor what was there before a full-screen program that ends meanwhile.
    let v = new_session(&c, sh("echo old-MARK; seq 1 100; printf '\\033[?1049hin-MARK'; sleep 1; printf '\\033[?1049l'; echo back; exec sleep 60"));
    wait_text(&c, &v, "in-MARK");
    let late = c.call("terminal.wait_text", json!({"block": v, "text": "old-MARK", "timeout_ms": 1800}));
    assert_eq!(late.unwrap_err().code, "timeout");
    wait_text(&c, &v, "back");
    for i in 1..7 {
        let (c2, _rx2) = d.client();
        let b2 = b.clone();
        let waits = std::thread::spawn(move || c2.call("terminal.wait_text", json!({"block": b2, "text": format!("Listening-{i}"), "timeout_ms": 3000})));
        std::thread::sleep(Duration::from_millis(200));
        call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
        waits.join().unwrap().unwrap();
    }
}

#[test]
fn mistakes_that_would_only_show_later_are_listed() {
    let d = Daemon::new(Some(
        "hearth.bind('alt+x', 'send-text', { text = 'x' }) hearth.bind('alt+y', 'new-tab', { mode = 3, args = 5 }) hearth.bind('alt+z', 'new-tab', { mode = 'm', args = { a = 1 } })
         hearth.set{ listen = { 'tcp:127.0.0.1' }, action_timeout_ms = 1234 }",
    ));
    let (c, _rx) = d.client();
    let cfg = call(&c, "config.get", json!({}));
    let all: Vec<&str> = cfg["diagnostics"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
    assert_eq!(all.len(), 4, "{all:?}");
    for want in ["for 'text'", "for 'mode'", "for 'args'", "'tcp:127.0.0.1' is not an address"] {
        assert!(all.iter().any(|x| x.contains(want)), "{want}: {all:?}");
    }
    assert_eq!((&cfg["bindings"][2]["mode"], &cfg["bindings"][2]["args"]), (&json!("m"), &json!({"a": 1})));
    assert_eq!((&cfg["settings"]["action_timeout_ms"], &cfg["settings"]["whois"]), (&json!(1234), &json!("tailscale")));
    // A program that is not found, and a directory that is none.
    let e = c.call("session.create", json!({"command": ["no-such-tool"]})).unwrap_err();
    assert!(e.message.contains("--shell interactive"), "{}", e.message);
    let file = d.dir.join("daemon.log").display().to_string();
    let r = d.cli(&["new", "-c", &file]);
    assert!(!r.status.success() && String::from_utf8_lossy(&r.stderr).contains("not a directory"), "{r:?}");
}

#[test]
fn listen_addresses_are_checked() {
    let good = ["tcp:::1:0", "tcp:127.0.0.1:0", "127.0.0.1:0", "tcp:[::1]:0", "tcp:localhost:0"];
    let bad = ["tcp:fd7a:115c:a1e0::1", "tcp:7701", "tcp:localhost", "tcp:127.0.0.1:99999"];
    for a in good.iter().chain(&bad) {
        let d = Daemon::new(Some(&format!("hearth.set{{ listen = {{ '{a}' }} }}")));
        let (c, _rx) = d.client();
        let diags = call(&c, "config.get", json!({}))["diagnostics"].to_string();
        assert_eq!(diags.contains("is not an address"), bad.contains(a), "{a}: {diags}");
    }
}

#[test]
fn closed_terminals_release_their_threads_and_files() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let pid = d.child.as_ref().unwrap().id();
    let count = |what: &str| std::fs::read_dir(format!("/proc/{pid}/{what}")).unwrap().count();
    // A first terminal settles one-time threads (Lua, accept, ...).
    let b = new_session(&c, sh("sleep 3600"));
    call(&c, "block.close", json!({"block": b}));
    std::thread::sleep(Duration::from_millis(500));
    let (threads, fds) = (count("task"), count("fd"));
    for _ in 0..10 {
        let b = new_session(&c, sh("echo hi; sleep 3600"));
        wait_text(&c, &b, "hi");
        call(&c, "block.close", json!({"block": b}));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while (count("task"), count("fd")) != (threads, fds) {
        assert!(Instant::now() < deadline, "threads {} (was {threads}), fds {} (was {fds})", count("task"), count("fd"));
        std::thread::sleep(Duration::from_millis(100));
    }
    // A closed terminal still reports how it ended.
    assert_eq!(call(&c, "block.info", json!({"block": b}))["running"], false);
}

#[test]
fn closes_are_logged_with_what_and_who() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let me = c.welcome["client_id"].as_str().unwrap().to_string();
    let v = call(&c, "session.create", json!({"name": "logged", "command": ["sleep", "600"]}));
    let b = v["block"].as_str().unwrap().to_string();
    // A command that has ended: its line may hold a secret.
    let ended = call(&c, "window.create", json!({"session": "logged", "command": ["TOKEN=secret-1 true"], "shell": "interactive"}))["block"].clone();
    call(&c, "terminal.wait", json!({"block": ended, "timeout_ms": 10000}));
    call(&c, "block.close", json!({"block": ended}));
    let w2 = call(&c, "window.create", json!({"session": "logged", "name": "second", "command": ["sleep", "601"]}));
    call(&c, "window.close", json!({"window": w2["window"]}));
    call(&c, "block.close", json!({"block": b}));
    let log = std::fs::read_to_string(d.dir.join("daemon.log")).unwrap();
    assert!(log.contains(&format!("closed terminal {} (ended) by", ended.as_str().unwrap())) && !log.contains("secret-1"), "{log}");
    let tab = log.lines().find(|l| l.contains("closed tab")).unwrap_or_else(|| panic!("no tab close in log:\n{log}"));
    assert!(tab.contains("\"second\"") && tab.contains("sleep") && tab.contains(&format!("by {me} (app e2e, uid:")), "{tab}");
    let term = log.lines().rfind(|l| l.contains("closed terminal")).unwrap_or_else(|| panic!("no terminal close in log:\n{log}"));
    assert!(term.contains(&b) && term.contains("sleep") && term.contains(&me), "{term}");
}

#[test]
fn bash_completes_commands_options_and_ids() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("sleep 60"));
    let complete_line = |line: &str, words: &[&str]| -> Vec<String> {
        let script = format!(". '{}/../../packaging/hearth.bash'; COMP_LINE=$1; shift; COMP_WORDS=(\"$@\"); COMP_CWORD=$(($#-1)); _hearth; printf '%s\\n' \"${{COMPREPLY[@]}}\"", env!("CARGO_MANIFEST_DIR"));
        let path = format!("{}:{}", bin("hearth").parent().unwrap().display(), std::env::var("PATH").unwrap());
        let out = Command::new("bash").args(["-c", &script, "bash", line]).args(words).env("PATH", path).env("HEARTH_SOCKET", d.dir.join("s.sock")).env("HEARTH_RUNTIME_DIR", &d.dir).output().unwrap();
        assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().lines().map(String::from).filter(|l| !l.is_empty()).collect()
    };
    let complete = |words: &[&str]| complete_line(&words.join(" "), words);
    assert_eq!(complete(&["hearth", "clo"]), ["close-window", "close-session"]);
    assert_eq!(complete(&["hearth", "split", "-t", ""]), [b.as_str()]);
    assert_eq!(complete(&["hearth", "--json", "capture", "--f"]), ["--format"]);
    assert_eq!(complete(&["hearth", "server", "st"]), ["status", "stop", "start"]);
    assert_eq!(complete(&["hearth", "agent", "status", "b"]), ["blocked"]);
    let host = format!("unix:{}", d.dir.join("s.sock").display());
    assert_eq!(complete(&["hearth", "-H", &host, "split", "-t", ""]), [b.as_str()]);
    // In the pieces bash makes of it.
    let path = d.dir.join("s.sock").display().to_string();
    assert_eq!(complete_line(&format!("hearth -H unix:{path} split -t "), &["hearth", "-H", "unix", ":", &path, "split", "-t", ""]), [b.as_str()]);
    assert_eq!(complete_line("hearth --host ssh:me@box att", &["hearth", "--host", "ssh", ":", "me", "@", "box", "att"]), ["attach"]);
    assert_eq!(complete_line("hearth --host tcp:box:77 att", &["hearth", "--host", "tcp", ":", "box", ":", "77", "att"]), ["attach"]);
    // A word that only ends like that is a word of its own.
    assert_eq!(complete_line("hearth wait --text foo: --time", &["hearth", "wait", "--text", "foo", ":", "--time"]), ["--timeout"]);
    assert_eq!(complete_line("hearth  run -- : ech", &["hearth", "run", "--", ":", "ech"]), [""; 0], "left to bash");
    assert_eq!(complete(&["hearth", "--host", "ssh:nowhere.invalid", "split", "-t", ""]), [""; 0]);
    assert!(complete(&["hearth", "run", "--", "ech"]).contains(&"echo".to_string()));
    assert_eq!(complete(&["hearth", "run", "--", "cat", "ech"]), [""; 0], "left to bash");
    // Every command in the help, and none that is not a command.
    let help = Command::new(bin("hearth")).arg("--help").output().unwrap();
    let help = String::from_utf8([help.stdout, help.stderr].concat()).unwrap();
    let all = complete(&["hearth", ""]);
    for l in help.lines().filter(|l| l.starts_with("  ") && !l.starts_with("   ")) {
        let name = l.split_whitespace().next().unwrap();
        assert!(all.iter().any(|a| a == name), "{name} is not completed");
    }
    for a in all.iter().filter(|a| !a.starts_with('-')) {
        assert!(help.split(|ch: char| !(ch.is_alphanumeric() || ch == '-')).any(|w| w == a), "{a} is not in the help");
    }
}

#[test]
fn a_capture_too_big_for_one_answer_keeps_the_newest_lines() {
    let d = Daemon::new(Some("hearth.set{ history = 1e5 }"));
    let (c, _rx) = d.client();
    let script = r#"awk 'BEGIN { for (l = 0; l < 70000; l++) { s = ""; for (i = 0; i < 6; i++) s = s sprintf("\033[3%dmcolored \"%d\" ", i + 1, l); print s } print "\033[0mbig-done" }'; sleep 600"#;
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script], "cols": 120, "rows": 20}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.wait_text", json!({"block": b, "text": "big-done", "timeout_ms": 60000}));
    for (format, whole) in [("text", true), ("html", false), ("vt", false)] {
        let r = c.call("terminal.capture", json!({"block": b, "format": format, "history": true})).unwrap_or_else(|e| panic!("{format}: {e}"));
        let text = r["content"].as_str().unwrap();
        assert_eq!(r["truncated"], !whole, "{format}, {} bytes", text.len());
        assert!(text.contains("69999") && text.contains("big-done"), "{format}");
        assert_eq!(format == "html", text.starts_with("<pre class=\"hearth-capture\">"));
    }
    let out = d.cli(&["capture", "-t", &b, "--history", "--format", "html"]);
    assert!(out.status.success() && out.stdout.len() > 5 << 20);
    assert!(String::from_utf8_lossy(&out.stderr).contains("oldest lines are left out"));
}

#[test]
fn typing_into_an_ended_terminal_is_an_error() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("exit 3"));
    call(&c, "terminal.wait", json!({"block": b, "timeout_ms": 5000}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while c.call("terminal.send_text", json!({"block": b, "text": "x"})).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    for args in [["send", "-t", &b, "x"], ["keys", "-t", &b, "Enter"]] {
        let out = d.cli(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("the terminal has ended"));
    }
}

#[test]
fn an_empty_name_is_not_a_window_or_session() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    new_session(&c, sh("sleep 60"));
    assert_eq!(d.cli(&["close-window", ""]).status.code(), Some(3));
    assert_eq!(d.cli(&["close-session", ""]).status.code(), Some(3));
    let s = &call(&c, "session.bootstrap", json!({}))["sessions"];
    assert_eq!(s[0]["windows"].as_array().unwrap().len(), 1);
}

#[test]
fn an_action_that_catches_its_timeout_still_ends() {
    let d = Daemon::new(Some("hearth.set{ action_timeout_ms = 300 }\nhearth.action{ name = 'stuck', run = function() while true do pcall(function() while true do end end) end end }\nhearth.action{ name = 'aside', run = function() coroutine.wrap(function() while true do pcall(function() while true do end end) end end)() end }\nhearth.action{ name = 'fine', run = function() local n = 0; for i = 1, 1e5 do n = n + 1 end; return n end }"));
    let (c, _rx) = d.client();
    let t0 = Instant::now();
    for name in ["stuck", "aside"] {
        assert_eq!(c.call_timeout("action.run", json!({"name": name}), Duration::from_secs(10)).unwrap_err().code, "timeout");
    }
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert_eq!(call(&c, "action.run", json!({"name": "fine"}))["result"], 100000);
}

#[test]
fn agent_remove_takes_away_a_file_it_made() {
    let d = Daemon::new(None);
    let home = d.dir.join("agents");
    std::fs::create_dir(&home).unwrap();
    for (args, there) in [("setup", true), ("remove", false)] {
        let mut cmd = Command::new(bin("hearth"));
        let out = cmd.args(["agent", args, "--agent", "codex"]).envs(Daemon::env_for(&d.dir)).env("CODEX_HOME", home.join("codex")).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(home.join("codex/AGENTS.md").exists(), there, "{args}");
    }
}

#[test]
fn an_action_knows_where_it_was_run() {
    let d = Daemon::new(Some("hearth.action{ name = 'where', run = function(a, ctx) return { block = ctx.block, window = ctx.window, session = ctx.session, none = ctx.block == nil } end }"));
    let (c, _rx) = d.client();
    let ids = call(&c, "session.create", json!({"command": sh("sleep 60")}));
    let run = |block: Option<&str>| {
        let mut cmd = Command::new(bin("hearth"));
        cmd.args(["--json", "action", "run", "where"]).envs(Daemon::env_for(&d.dir)).env_remove("HEARTH_BLOCK");
        let out = cmd.envs(block.map(|b| ("HEARTH_BLOCK", b))).output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    };
    let at = run(ids["block"].as_str());
    assert_eq!((&at["block"], &at["session"], &at["none"]), (&ids["block"], &ids["session"], &json!(false)));
    assert!(at["window"].is_string());
    assert_eq!(run(None), json!({"none": true}));
    assert_eq!(run(Some("b999")), json!({"none": true}));
}

#[test]
fn the_ssh_bridge_ends_with_the_server_behind_it() {
    let mut d = Daemon::new(None);
    let mut argv = vec!["env".to_string()];
    argv.extend(Daemon::env_for(&d.dir).iter().map(|(k, v)| format!("{k}={v}")));
    argv.extend([bin("hearth").display().to_string(), "proxy".into()]);
    let (_c, rx) = Client::connect(&Target::Command(argv), "app", "t").unwrap();
    // No goodbye: only the bridge can tell.
    d.stop(libc::SIGKILL);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Incoming::Closed(_)) => break,
            Ok(_) => {}
            Err(e) => panic!("still connected: {e}"),
        }
    }
}

#[test]
fn a_script_ends_with_its_server() {
    let mut d = Daemon::new(None);
    let file = d.dir.join("wait.lua");
    std::fs::write(&file, "hearth.on('session.changed', function() end)\nprint('waiting')\nhearth.run()").unwrap();
    let mut child = Command::new(bin("hearth")).arg("lua").arg(&file).envs(Daemon::env_for(&d.dir)).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut line = [0; 8];
    std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut line).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    d.stop(libc::SIGKILL);
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the script did not end");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("connection closed"), "{out:?}");
}

#[test]
fn programs_get_the_colors_of_the_client_they_are_used_from() {
    let d = Daemon::new(None);
    let ((dark, _rx), (light, _rx2)) = (d.client(), d.client());
    let ask = "stty raw -echo; echo ready; while head -c 1 >/dev/null; do printf '\\033]11;?\\033\\\\'; head -c 24 | tr -d '\\033'; echo; done";
    let b = new_session(&dark, sh(ask));
    wait_text(&dark, &b, "ready");
    call(&dark, "client.set", json!({"foreground": "#ffffff", "background": "#101010"}));
    call(&light, "client.set", json!({"foreground": "#000000", "background": "#fafafa"}));
    let subs: Vec<u32> = [&dark, &light].iter().map(|c| call(c, "terminal.attach", json!({"block": b, "cols": 80, "rows": 24}))["sub"].as_u64().unwrap() as u32).collect();
    // The light one came last, but it is typed in from the dark one.
    dark.send_input(subs[0], 1, b"x").unwrap();
    wait_text(&dark, &b, "1010/1010/1010");
    light.send_input(subs[1], 1, b"x").unwrap();
    wait_text(&dark, &b, "fafa/fafa/fafa");
    drop(light);
    // One that left does not decide any more.
    std::thread::sleep(Duration::from_millis(200));
    call(&dark, "terminal.send_text", json!({"block": b, "text": "x"}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while call(&dark, "terminal.capture", json!({"block": b}))["content"].as_str().unwrap().matches("1010/1010/1010").count() < 2 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_cli_runs_actions_on_an_older_server() {
    let dir = Daemon::dir();
    let sock = dir.join("old.sock");
    let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    // As 0.1.3 answers: it knows no `block`.
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        proto::read_frame(&mut s).unwrap();
        proto::write_frame(&mut s, &Frame::Json(json!({"type": "welcome", "client_id": "c1", "version": 1, "server": {"version": "0.1.3"}}))).unwrap();
        while let Ok(Some(Frame::Json(r))) = proto::read_frame(&mut s) {
            let mut a = json!({"type": "response", "id": r["id"], "ok": true, "result": if r["method"] == "action.list" { json!([]) } else { json!({"result": "ran"}) }});
            if !r["params"]["block"].is_null() {
                a = json!({"type": "response", "id": r["id"], "ok": false, "error": {"code": "invalid_params", "message": "action.run: unknown parameter 'block'"}});
            }
            proto::write_frame(&mut s, &Frame::Json(a)).unwrap();
        }
    });
    let mut cmd = Command::new(bin("hearth"));
    cmd.args(["action", "run", "x"]).envs(Daemon::env_for(&dir)).env("HEARTH_SOCKET", &sock).env("HEARTH_BLOCK", "b1");
    let out = cmd.output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("ran"), "{out:?}");
}

#[test]
fn server_stop_returns_when_the_server_is_gone() {
    let mut d = Daemon::new(None);
    let (c, _rx) = d.client();
    // Ignores the hangup, so ending it takes its time.
    let b = new_session(&c, sh("trap '' HUP; echo up; while true; do sleep 1; done"));
    wait_text(&c, &b, "up");
    drop(c);
    assert!(d.cli(&["server", "stop", "--force"]).status.success());
    assert!(std::os::unix::net::UnixStream::connect(&d.sock).is_err());
    let deadline = Instant::now() + Duration::from_millis(500);
    while d.child.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "still there");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_flood_of_bells_and_titles_does_not_cut_viewers_off() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    let b = new_session(&c, sh("read x; for i in $(seq 200000); do printf '\\a\\033]0;t%d\\a\\033]9;same\\a' $i; done; echo all-$((1+1)); read x; printf '\\a'; sleep 60"));
    call(&c, "events.subscribe", json!({}));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    let deadline = Instant::now() + Duration::from_secs(60);
    let start = Instant::now();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut title = String::new();
    // Until the last title is here: what is held back is not lost.
    while title != "t200000" {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Incoming::Event(v)) if v["data"]["block"] == *b => {
                *seen.entry(v["event"].as_str().unwrap().to_string()).or_default() += 1;
                if v["event"] == "terminal.title" {
                    title = v["data"]["title"].as_str().unwrap_or("").to_string();
                }
            }
            Ok(Incoming::Closed(why)) => panic!("cut off: {why:?}"),
            Ok(_) => {}
            Err(_) => panic!("the last title never came, only {title}"),
        }
    }
    let most = start.elapsed().as_millis() as usize / 50 + 3;
    for kind in ["terminal.bell", "terminal.title", "terminal.notify"] {
        assert!((1..=most).contains(&seen[kind]), "{kind}: {} in {:?}", seen[kind], start.elapsed());
    }
    // A single bell comes at once.
    std::thread::sleep(Duration::from_millis(200));
    while rx.try_recv().is_ok() {}
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    loop {
        match rx.recv_timeout(Duration::from_secs(2)).expect("a bell") {
            Incoming::Event(v) if v["event"] == "terminal.bell" => break,
            _ => {}
        }
    }
}

#[test]
fn close_commands_return_when_the_programs_are_gone() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    // Takes a moment to end after the hangup.
    let slow = "trap 'sleep 0.4; exit' HUP; echo up; while true; do sleep 0.1; done";
    for how in ["kill", "close-window", "close-session"] {
        let v = call(&c, "session.create", json!({"command": sh(slow), "cols": 60, "rows": 12}));
        let b = v["block"].as_str().unwrap();
        wait_text(&c, b, "up");
        let pid = call(&c, "block.info", json!({"block": b}))["pid"].as_u64().unwrap();
        let args = match how {
            "kill" => vec!["kill", "-t", b],
            "close-window" => vec![how, v["window"].as_str().unwrap()],
            _ => vec![how, v["session"].as_str().unwrap()],
        };
        let out = d.cli(&args);
        assert!(out.status.success(), "{how}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "{how}: still there");
    }
}

#[test]
fn a_job_left_behind_does_not_hold_a_closed_terminal() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let threads = || std::fs::read_dir(format!("/proc/{}/task", d.child.as_ref().unwrap().id())).unwrap().count();
    let keep = call(&c, "session.create", json!({"command": ["cat"]}));
    let before = threads();
    let v = call(&c, "window.create", json!({"session": keep["session"], "command": sh("stty raw; setsid sleep 20 & echo up; sleep 20")}));
    let b = v["block"].as_str().unwrap();
    wait_text(&c, b, "up");
    // More than fits: the rest waits for the program to read.
    call(&c, "terminal.send_text", json!({"block": b, "text": "x".repeat(1 << 20)}));
    call(&c, "block.close", json!({"block": b}));
    let end = Instant::now() + Duration::from_secs(10);
    while threads() > before {
        assert!(Instant::now() < end, "{} threads, {before} before", threads());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn programs_the_config_starts_can_be_ended() {
    let d = Daemon::new(Some("os.execute('sleep 30 & echo $! > \"$HEARTH_CONFIG_DIR/pid\"')\n"));
    let end = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        match std::fs::read_to_string(d.dir.join("cfg/pid")) {
            Ok(p) if p.ends_with('\n') => break p,
            _ => assert!(Instant::now() < end, "not started"),
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // All are, for a moment, while it is being started.
    let clear = || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", pid.trim())).unwrap();
        status.lines().any(|l| l.starts_with("SigBlk") && l.ends_with("0000000000000000"))
    };
    while !clear() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let clear = clear();
    unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    assert!(clear);
}

#[test]
fn a_second_server_leaves_the_saved_layout_alone() {
    let d = Daemon::start(Daemon::dir(), None, &[]);
    let (c, _rx) = d.client();
    call(&c, "session.create", json!({"name": "mine", "command": ["cat"]}));
    let file = d.dir.join("state/state.json");
    let end = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&file).is_ok_and(|t| t.contains("mine")) {
        assert!(Instant::now() < end, "not saved");
        std::thread::sleep(Duration::from_millis(20));
    }
    let other = d.dir.join("other.sock");
    let mut second = Command::new(env!("CARGO_BIN_EXE_hearthd")).envs(Daemon::env_for(&d.dir)).env("HEARTH_SOCKET", &other).stderr(Stdio::null()).spawn().unwrap();
    let c2 = loop {
        if let Ok((c, _)) = Client::connect(&Target::Unix(other.clone()), "app", "e2e") {
            break c;
        }
        assert!(Instant::now() < end, "no second server");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(call(&c2, "session.list", json!({})), json!([]));
    call(&c2, "session.create", json!({"name": "theirs", "command": ["cat"]}));
    call(&c2, "server.stop", json!({"force": true}));
    second.wait().unwrap();
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("mine") && !saved.contains("theirs"), "{saved}");
}

#[test]
fn cli_attach_into_a_pipe_leaves_the_size_alone_and_ends_cleanly() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = call(&c, "session.create", json!({"command": sh("printf '\\033[?1003h\\033[>4;2mready'; cat"), "cols": 133, "rows": 41}))["block"].as_str().unwrap().to_string();
    wait_text(&c, &b, "ready");
    let mut child = Command::new(bin("hearth")).args(["attach", "-t", &b]).env_remove("HEARTH_BLOCK").envs(Daemon::env_for(&d.dir)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut got = Vec::new();
    let mut buf = [0; 4096];
    while !String::from_utf8_lossy(&got).contains("ready") {
        let n = out.read(&mut buf).unwrap();
        assert!(n > 0, "{}", String::from_utf8_lossy(&got));
        got.extend(&buf[..n]);
    }
    let info = call(&c, "block.info", json!({"block": b}));
    assert_eq!((&info["cols"], &info["rows"]), (&json!(133), &json!(41)));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    out.read_to_end(&mut got).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(128 + 15));
    let got = String::from_utf8_lossy(&got);
    assert!(got.contains("\x1b[?1003l"), "{got:?}");
    assert!(!got.contains("\x1b[>4"), "{got:?}");
}

#[test]
fn cli_arguments_after_two_dashes_count() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("exec cat"));
    // It ended the terminal it was typed in.
    let out = Command::new(bin("hearth")).args(["kill", "--", "b99"]).env("HEARTH_SOCKET", &d.sock).env("HEARTH_BLOCK", &b).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected argument 'b99'"), "{out:?}");
    call(&c, "block.info", json!({"block": b}));
    // A name may start with a dash.
    let tab = || call(&c, "session.bootstrap", json!({"subscribe": false}))["sessions"][0]["windows"][0].clone();
    let out = d.cli(&["rename", "window", tab()["id"].as_str().unwrap(), "--", "-x"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(tab()["name"], "-x");
    assert!(d.cli(&["send", "-t", &b, "a", "--", "-b"]).status.success());
    wait_text(&c, &b, "a -b");
}

#[test]
fn cli_lua_scripts_get_their_arguments_as_typed() {
    use std::os::unix::ffi::OsStrExt;
    let d = Daemon::new(None);
    let file = d.dir.join("args.lua");
    std::fs::write(&file, "print(table.concat(arg, '|'))").unwrap();
    let out = d.cli(&["lua", file.to_str().unwrap(), "-v", "--json", "--", "-h"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "-v|--json|--|-h\n", "{out:?}");
    // A script that is run by its name.
    std::fs::write(&file, "#!/usr/bin/env -S hearth lua\nprint('ran') error('here')").unwrap();
    let out = d.cli(&["lua", file.to_str().unwrap()]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n", "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("args.lua:2: here"), "{out:?}");
    // Not a crash.
    let out = Command::new(bin("hearth")).arg("send").arg(std::ffi::OsStr::from_bytes(b"\xff")).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn input_a_program_never_reads_is_refused_at_some_point() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("stty raw -echo; echo up; sleep 60"));
    wait_text(&c, &b, "up");
    let text = "x".repeat(4 << 20);
    let sent = (0..40).take_while(|_| c.call("terminal.send_text", json!({"block": b, "text": text})).is_ok()).count();
    assert!((10..30).contains(&sent), "{sent}");
}

#[test]
fn stopping_a_stopped_server_does_not_start_one() {
    let mut d = Daemon::new(None);
    d.stop(libc::SIGTERM);
    let out = d.cli(&["server", "stop"]);
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).trim()), (Some(0), "not running"), "{out:?}");
    assert!(std::os::unix::net::UnixStream::connect(&d.sock).is_err());
    // Nor one behind a proxy, which starts one for everybody else.
    let env: Vec<String> = Daemon::env_for(&d.dir).iter().map(|(k, v)| format!("{k}={v}")).collect();
    let far = format!("cmd:env {} {} proxy", env.join(" "), bin("hearth").display());
    let out = d.cli(&["--host", &far, "server", "stop"]);
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).trim()), (Some(0), "not running"), "{out:?}");
    // ssh passes on no environment, only the command.
    let ssh = d.dir.join("bin/ssh");
    std::fs::create_dir_all(ssh.parent().unwrap()).unwrap();
    std::fs::write(&ssh, "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift 2\nunset HEARTH_NO_START\nexec \"$@\"\n").unwrap();
    std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}:/usr/bin:/bin", ssh.parent().unwrap().display(), bin("hearth").parent().unwrap().display());
    let out = Command::new(bin("hearth")).args(["--host", "ssh:box", "server", "stop"]).envs(Daemon::env_for(&d.dir)).env("PATH", path).output().unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).trim()), (Some(0), "not running"), "{out:?}");
    assert!(std::os::unix::net::UnixStream::connect(&d.sock).is_err());
}

#[test]
fn null_is_nil_in_lua() {
    let config = r#"hearth.action{ name = "exit", args = { { name = "b", type = "string" } }, run = function(a)
        local i = hearth.api.block_info{ block = a.b }
        return i.exit and "ended" or "runs"
    end }"#;
    let d = Daemon::new(Some(config));
    let (c, _rx) = d.client();
    let b = new_session(&c, sh("sleep 60"));
    assert_eq!(call(&c, "action.run", json!({"name": "exit", "args": {"b": b}})).to_string().contains("runs"), true);
    let file = d.dir.join("null.lua");
    std::fs::write(&file, "print(hearth.api.block_info{ block = arg[1] }.exit)").unwrap();
    let out = d.cli(&["lua", file.to_str().unwrap(), &b]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nil\n", "{out:?}");
    // A server that goes away has an exit status of its own.
    std::fs::write(&file, "hearth.call('server.stop', { force = true }) hearth.on('*', print) hearth.run()").unwrap();
    assert_eq!(d.cli(&["lua", file.to_str().unwrap()]).status.code(), Some(7));
}

#[test]
fn numbers_in_commands_and_env_are_passed_on() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    let v = call(&c, "session.create", json!({"command": ["sh", "-c", "echo $PORT-$0; sleep 60", 5], "env": {"PORT": 3000}}));
    wait_text(&c, v["block"].as_str().unwrap(), "3000-5");
    for bad in [json!({"command": ["sh", null]}), json!({"env": {"A": {}}})] {
        assert_eq!(c.call("session.create", bad).unwrap_err().code, "invalid_params");
    }
    assert_eq!(call(&c, "server.status", json!({}))["blocks"], 1);
}

#[test]
fn closing_says_so_once_and_waits_for_a_tab_given_by_name() {
    let d = Daemon::new(None);
    let (c, rx) = d.client();
    call(&c, "events.subscribe", json!({}));
    let s = call(&c, "session.create", json!({"command": sh("sleep 60")}))["session"].clone();
    let pids = d.dir.join("pid");
    let slow = sh(&format!("trap 'sleep 0.5; exit' HUP; echo $$ > {}; echo up; while :; do sleep 0.1; done", pids.display()));
    let b = call(&c, "window.create", json!({"session": s, "name": "slow", "command": slow}))["block"].as_str().unwrap().to_string();
    wait_text(&c, &b, "up");
    let pid = std::fs::read_to_string(&pids).unwrap();
    assert!(d.cli(&["close-window", "slow"]).status.success());
    assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists(), "still running");
    call(&c, "session.close", json!({"session": s}));
    call(&c, "session.create", json!({"name": "after"}));
    let mut closed = 0;
    while let Ok(m) = rx.recv_timeout(Duration::from_secs(5)) {
        let Incoming::Event(v) = m else { continue };
        closed += (v["event"] == "session.closed") as i32;
        if v["event"] == "session.changed" && v["data"]["session"]["name"] == "after" {
            break;
        }
    }
    assert_eq!(closed, 1);
}

#[test]
fn the_size_does_not_stay_with_one_who_is_gone() {
    let d = Daemon::new(None);
    let (viewer, _rxv) = d.client();
    let (other, _rxo) = d.client();
    let b = new_session(&viewer, sh("sleep 60"));
    let sub = call(&viewer, "terminal.attach", json!({"block": b}))["sub"].clone();
    call(&viewer, "terminal.resize", json!({"sub": sub, "cols": 70, "rows": 20}));
    // Takes it without viewing the terminal, and leaves.
    call(&other, "block.own", json!({"block": b, "mode": "take"}));
    drop(other);
    let deadline = Instant::now() + Duration::from_secs(5);
    while call(&viewer, "block.info", json!({"block": b}))["owner"] != viewer.welcome["client_id"] {
        assert!(Instant::now() < deadline, "the size stays with a client that is gone");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_prompt_is_found_with_the_blank_after_it() {
    let d = Daemon::new(None);
    let (c, _rx) = d.client();
    for prompt in ["Password: ", "Continue? [y/N] ", "$ "] {
        let b = new_session(&c, json!(["sh", "-c", "printf %s \"$1\"; read x", "sh", prompt]));
        wait_text(&c, &b, prompt);
    }
    let b = new_session(&c, sh("echo '$HOME'; read x"));
    wait_text(&c, &b, "HOME");
    assert!(c.call("terminal.wait_text", json!({"block": b, "text": "$ ", "timeout_ms": 300})).is_err());
}
