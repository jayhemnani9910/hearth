//! GUI tests: the real hearth-app, headless on a GTK Broadway display,
//! against a real hearthd. The app is driven over remote control
//! (`client.action`) and inspected through its probe file
//! (`HEARTH_APP_PROBE`), which reads the live VTE widgets.
//!
//! Needs `gtk4-broadwayd` (package libgtk-4-bin) and `cargo build` first.

mod screen;

use hearth_core::conn::{Client, Incoming, Target};
use screen::{Screen, ALT, CTRL, SHIFT};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

fn bin(name: &str) -> PathBuf {
    let p = PathBuf::from(env!("CARGO_BIN_EXE_hearth-app")).with_file_name(name);
    assert!(p.exists(), "{} missing: run `cargo build` before the tests", p.display());
    p
}

fn kill(c: &mut Child) {
    let _ = c.kill();
    let _ = c.wait();
}

struct Env {
    dir: PathBuf,
    display: u32,
    broadway: Child,
    daemon: Option<Child>,
    app: Option<Child>,
    nonce: u64,
}

impl Env {
    fn new(config: Option<&str>) -> Env {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or("/tmp".into());
        let dir = PathBuf::from(base).join(format!("hgui-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        std::fs::create_dir_all(dir.join("home")).unwrap();
        if let Some(c) = config {
            std::fs::write(dir.join("cfg/config.lua"), c).unwrap();
        }
        // Another run beside this one may have the number: its display would be
        // used, and be gone when that run ends.
        let mut display = 40 + (std::process::id() % 100) * 8 + n;
        while std::net::TcpListener::bind(("0.0.0.0", 8080 + display as u16)).is_err() {
            display = 40 + (N.fetch_add(1, Ordering::Relaxed) + std::process::id() * 7) % 900;
        }
        let mut broadway = Command::new("gtk4-broadwayd")
            .arg(format!(":{display}"))
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("broadway.log")).unwrap())
            .spawn()
            .expect("gtk4-broadwayd not found (install libgtk-4-bin)");
        let deadline = Instant::now() + Duration::from_secs(5);
        // Its page is served a moment before programs can connect.
        let socket = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or("/tmp".into())).join(format!("broadway{}.socket", display + 1));
        while std::net::TcpStream::connect(("127.0.0.1", 8080 + display as u16)).is_err() || std::os::unix::net::UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "broadwayd :{display} did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(broadway.try_wait().unwrap().is_none(), "display :{display} is taken by another program");
        Env { dir, display, broadway, daemon: None, app: None, nonce: 0 }
    }

    fn sock(&self) -> PathBuf {
        self.dir.join("s.sock")
    }

    fn envs(&self) -> Vec<(String, String)> {
        let d = |p: &str| self.dir.join(p).display().to_string();
        vec![
            // Test notifications must not show on the desktop.
            ("DBUS_SESSION_BUS_ADDRESS".into(), format!("unix:path={}", d("bus"))),
            ("HEARTH_RUNTIME_DIR".into(), self.dir.display().to_string()),
            ("HEARTH_SOCKET".into(), d("s.sock")),
            ("HEARTH_STATE_DIR".into(), d("state")),
            ("HEARTH_CONFIG_DIR".into(), d("cfg")),
            ("HEARTH_APP_PROBE".into(), d("probe.json")),
            ("GDK_BACKEND".into(), "broadway".into()),
            ("BROADWAY_DISPLAY".into(), format!(":{}", self.display)),
            // Shells must not depend on the user's dotfiles.
            ("SHELL".into(), "/bin/bash".into()),
            ("HOME".into(), d("home")),
            ("PATH".into(), format!("{}:{}", bin("hearthd").parent().unwrap().display(), std::env::var("PATH").unwrap_or_default())),
        ]
    }

    fn start_daemon(&mut self) {
        self.start_daemon_with(&["--no-persist"]);
    }

    fn start_daemon_with(&mut self, args: &[&str]) {
        let mut cmd = Command::new(bin("hearthd"));
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(std::fs::File::create(self.dir.join("daemon.log")).unwrap());
        cmd.envs(self.envs());
        self.daemon = Some(cmd.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(self.sock()).is_err() {
            assert!(Instant::now() < deadline, "daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn start_app(&mut self, args: &[&str]) {
        let _ = std::fs::remove_file(self.dir.join("probe.json"));
        let mut cmd = Command::new(bin("hearth-app"));
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(std::fs::File::create(self.dir.join("app.log")).unwrap());
        cmd.envs(self.envs());
        self.app = Some(cmd.spawn().unwrap());
    }

    fn client(&self) -> (Client, Receiver<Incoming>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Client::connect(&Target::Unix(self.sock()), "cli", "gui-test") {
                Ok(c) => return c,
                Err(e) => {
                    assert!(Instant::now() < deadline, "cannot connect: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// Sends a GUI action; returns how many apps received it.
    fn act(&self, c: &Client, action: &str, args: Value) -> u64 {
        let r = c.call("client.action", json!({"action": action, "args": args})).unwrap();
        r["delivered"].as_u64().unwrap()
    }

    /// The app's state after everything sent so far. While the app is
    /// disconnected (no remote control), a state written after this call.
    fn probe(&mut self, c: &Client) -> Value {
        let path = self.dir.join("probe.json");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // A probe sent just as the link drops never reaches the app, so
            // ask again rather than wait for an answer that can't come.
            self.nonce += 1;
            let n = self.nonce;
            let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
            let via_server = c.call("client.action", json!({"action": "probe", "args": {"nonce": n}})).is_ok();
            let retry = Instant::now() + Duration::from_secs(1);
            while Instant::now() < retry {
                if let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
                    let fresh = if via_server { v["nonce"] == n } else { v["written_ms"].as_u64().unwrap_or(0) > since };
                    if fresh {
                        return v;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(Instant::now() < deadline, "no probe answer; app log:\n{}", self.app_log());
        }
    }

    /// Probes until `f` accepts the app state.
    fn wait<T>(&mut self, c: &Client, what: &str, f: impl Fn(&Value) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = self.probe(c);
            if let Some(t) = f(&v) {
                return t;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}; last probe:\n{}\napp log:\n{}", serde_json::to_string_pretty(&v).unwrap(), self.app_log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until the app has connected and enabled remote control.
    fn wait_app(&self, c: &Client) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let list = c.call("client.list", json!({})).unwrap();
            if list.as_array().unwrap().iter().any(|x| x["kind"] == "app" && x["remote_control"] == true) {
                return;
            }
            assert!(Instant::now() < deadline, "app did not connect; log:\n{}", self.app_log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn app_log(&self) -> String {
        std::fs::read_to_string(self.dir.join("app.log")).unwrap_or_default()
    }

    fn stop_app(&mut self) {
        if let Some(mut a) = self.app.take() {
            kill(&mut a);
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop_app();
        if let Some(mut d) = self.daemon.take() {
            kill(&mut d);
        } else if let Ok(c) = Client::connect(&Target::Unix(self.sock()), "cli", "gui-test-cleanup") {
            // An autostarted server: stop it and its shells.
            let _ = c.0.call("server.stop", json!({"force": true}));
        }
        kill(&mut self.broadway);
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn call(c: &Client, m: &str, p: Value) -> Value {
    c.call(m, p).unwrap_or_else(|e| panic!("{m}: {}", e.message))
}

fn view(c: &Client) -> Value {
    call(c, "session.list", json!({}))
}

fn first_session(c: &Client) -> Value {
    let list = view(c);
    let id = list[0]["id"].as_str().expect("a session").to_string();
    call(c, "session.view", json!({"session": id}))
}

fn leaves(n: &Value, out: &mut Vec<String>) {
    if n["type"] == "leaf" {
        out.push(n["block"].as_str().unwrap().into());
    } else {
        leaves(&n["a"], out);
        leaves(&n["b"], out);
    }
}

/// Screen rows without trailing blanks, without trailing empty rows.
fn norm(s: &str) -> String {
    let mut v: Vec<&str> = s.lines().map(|l| l.trim_end()).collect();
    while v.last() == Some(&"") {
        v.pop();
    }
    v.join("\n")
}

/// The server's screen text, soft-wrapped rows joined like VTE's.
fn server_text(c: &Client, block: &str) -> String {
    norm(call(c, "terminal.capture", json!({"block": block, "join": true}))["content"].as_str().unwrap())
}

/// VTE's screen text; soft-wrapped rows come back joined.
fn pane_text(p: &Value, block: &str) -> String {
    norm(p["panes"][block]["text"].as_str().unwrap_or(""))
}

/// Types a line once the shell has drawn its prompt (readline discards
/// input that arrives while it sets up the terminal).
fn send(c: &Client, block: &str, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while server_text(c, block).is_empty() {
        assert!(Instant::now() < deadline, "{block} never drew a prompt");
        std::thread::sleep(Duration::from_millis(50));
    }
    call(c, "terminal.send_text", json!({"block": block, "text": format!("{text}\r")}));
}

fn wait_server_text(c: &Client, block: &str, needle: &str) {
    let r = c.call("terminal.wait_text", json!({"block": block, "text": needle, "timeout_ms": 10000}));
    assert!(r.is_ok(), "server never showed {needle:?} in {block}: {}", server_text(c, block));
}

/// The VTE widget shows exactly what the server's model holds.
fn assert_same_screen(e: &mut Env, c: &Client, block: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let got = pane_text(&e.probe(c), block);
        let want = server_text(c, block);
        if got == want {
            return;
        }
        assert!(Instant::now() < deadline, "VTE screen of {block} differs from the server\nserver: {want:?}\nVTE:    {got:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_file(p: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !p.exists() {
        assert!(Instant::now() < deadline, "{} never appeared", p.display());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn gui_p01_first_launch_starts_a_server_and_gives_a_working_terminal() {
    let mut e = Env::new(None);
    // No server running and no config: the app must start one itself.
    e.start_app(&["--remote-control"]);
    wait_for_file(&e.sock());
    let (c, _rx) = e.client();
    e.wait_app(&c);
    let p = e.wait(&c, "one attached, focused pane", |p| {
        let panes = p["panes"].as_object()?;
        (panes.len() == 1 && p["stack"] == "tabs").then(|| panes.keys().next().unwrap().clone()).filter(|b| p["panes"][b]["sub"].is_u64() && p["panes"][b]["focused"] == true)
    });
    let b = p;
    // Typing goes through VTE's commit signal, like a real keystroke.
    e.act(&c, "test-type", json!({"text": "echo first-$((40+2))\r"}));
    wait_server_text(&c, &b, "first-42");
    e.wait(&c, "output in the VTE widget", |p| pane_text(p, &b).contains("first-42").then_some(()));
    let s = first_session(&c);
    assert_eq!(s["windows"].as_array().unwrap().len(), 1);
}

#[test]
fn gui_p02_p03_programs_survive_the_app_and_vte_matches_the_server() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"name": "work"}));
    let b = ids["block"].as_str().unwrap().to_string();
    let pid = call(&c, "block.info", json!({"block": b}))["pid"].clone();
    e.start_app(&["--remote-control", "--session", "work"]);
    e.wait_app(&c);
    e.wait(&c, "pane attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    // Colors, wide characters, a hyperlink and a scroll region.
    send(&c, &b, "clear; printf '\\033[1;31mred\\033[0m wide:日本 \\033]8;;https://example.com\\033\\\\link\\033]8;;\\033\\\\\\n'; for i in 1 2 3; do echo line-$i; done; echo M$((1+0))");
    wait_server_text(&c, &b, "M1");
    assert_same_screen(&mut e, &c, &b);

    // Kill the app outright; the shell must not notice.
    e.stop_app();
    send(&c, &b, "echo while-away-$((2+3))");
    wait_server_text(&c, &b, "while-away-5");
    assert_eq!(call(&c, "block.info", json!({"block": b}))["pid"], pid);

    // A new app restores the exact screen from a snapshot.
    e.start_app(&["--remote-control", "--session", "work"]);
    e.wait_app(&c);
    assert_same_screen(&mut e, &c, &b);

    // Alternate screen with the primary screen kept underneath.
    send(&c, &b, "printf '\\033[?1049h\\033[H\\033[2Jfull-screen-app\\033[5;3Hat-5-3'; sleep 30");
    wait_server_text(&c, &b, "at-5-3");
    e.stop_app();
    e.start_app(&["--remote-control", "--session", "work"]);
    e.wait_app(&c);
    assert_same_screen(&mut e, &c, &b);
    call(&c, "terminal.send_keys", json!({"block": b, "keys": ["C-c"]}));
    send(&c, &b, "printf '\\033[?1049l'; echo back-$((1+1))");
    wait_server_text(&c, &b, "back-2");
    assert_same_screen(&mut e, &c, &b);
    assert!(server_text(&c, &b).contains("while-away-5"), "primary screen came back");
}

#[test]
fn gui_p04_p05_tabs_splits_zoom_and_divider_drag() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"name": "s"}));
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "first pane", |p| (p["panes"].as_object()?.len() == 1).then_some(()));

    e.act(&c, "split-right", json!({}));
    e.wait(&c, "focus on the new pane", |p| (p["panes"].as_object()?.len() == 2 && p["focused"] != p["panes"].as_object()?.keys().min().unwrap().as_str()).then_some(()));
    e.act(&c, "split-down", json!({}));
    // Each pane's PTY gets the size of its widget.
    let p = e.wait(&c, "three panes attached and sized", |p| {
        let panes = p["panes"].as_object()?;
        let ok = panes.len() == 3 && panes.values().all(|x| x["sub"].is_u64() && x["mapped"] == true && x["pty"] == json!([x["cols"], x["rows"]]));
        (ok && p["focused"].is_string()).then(|| p.clone())
    });
    let s = first_session(&c);
    let w = &s["windows"][0];
    let mut ids = vec![];
    leaves(&w["layout"], &mut ids);
    assert_eq!(ids.len(), 3);
    assert_eq!(w["layout"]["axis"], "horizontal");
    assert_eq!(w["layout"]["b"]["axis"], "vertical");
    // The split-off pane has focus, here and on the server.
    let focused = p["focused"].as_str().unwrap().to_string();
    assert_eq!(focused, ids[2]);
    assert_eq!(w["focus"], ids[2].as_str());

    // Columns of the left pane, once its PTY has the same size. Fonts differ
    // between systems, so only compared with the width before.
    let follows = |p: &Value| {
        let pp = &p["panes"][&ids[0]];
        (pp["pty"] == json!([pp["cols"], pp["rows"]])).then(|| pp["cols"].as_u64()).flatten()
    };
    let before = e.wait(&c, "left PTY at half width", follows);
    // Dragging the root divider is sent to the server as a ratio.
    let wid = w["id"].as_str().unwrap().to_string();
    e.act(&c, "test-drag", json!({"path": "", "ratio": 0.3}));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = first_session(&c)["windows"][0]["layout"]["ratio"].as_f64().unwrap();
        if (r - 0.3).abs() < 0.02 {
            break;
        }
        assert!(Instant::now() < deadline, "server ratio is {r}, wanted ~0.3");
        std::thread::sleep(Duration::from_millis(50));
    }
    e.wait(&c, "left PTY follows the narrower pane", |p| (follows(p)? < before).then_some(()));
    // A ratio set elsewhere moves our divider, and resizes the PTYs.
    call(&c, "layout.set_ratio", json!({"window": wid, "path": "", "ratio": 0.7}));
    e.wait(&c, "divider at 0.7", |p| {
        let d = p["tabs"][0]["dividers"].as_array()?.iter().find(|d| d["path"] == "")?.clone();
        let pos = d["position"].as_f64()? / d["max"].as_f64()?;
        ((pos - 0.7).abs() < 0.02).then_some(())
    });
    e.wait(&c, "left PTY follows the wider pane", |p| (follows(p)? > before).then_some(()));

    // Zoom shows only the focused pane; unzoom restores the split.
    e.act(&c, "zoom", json!({}));
    e.wait(&c, "zoomed", |p| (p["panes"][&ids[2]]["mapped"] == true && p["panes"][&ids[0]]["mapped"] == false).then_some(()));
    e.act(&c, "zoom", json!({}));
    e.wait(&c, "unzoomed", |p| p["panes"].as_object()?.values().all(|x| x["mapped"] == true).then_some(()));
    // So does going to a pane it hides.
    e.act(&c, "zoom", json!({}));
    e.wait(&c, "zoomed again", |p| (p["panes"][&ids[0]]["mapped"] == false && p["panes"][&ids[2]]["focused"] == true).then_some(()));
    e.act(&c, "focus-left", json!({}));
    e.wait(&c, "the pane on the left", |p| (p["panes"][&ids[0]]["focused"] == true && p["panes"][&ids[2]]["mapped"] == true).then_some(()));

    // Tabs: new, reorder from another client, close from another client.
    e.act(&c, "new-tab", json!({}));
    let p = e.wait(&c, "two tabs, the new one selected", |p| {
        let t = p["tabs"].as_array()?;
        (t.len() == 2 && t[1]["selected"] == true).then(|| p.clone())
    });
    let new_wid = p["tabs"][1]["window"].as_str().unwrap().to_string();
    call(&c, "window.move", json!({"window": new_wid, "index": 0}));
    e.wait(&c, "tab order follows the server", |p| (p["tabs"][0]["window"] == new_wid.as_str()).then_some(()));
    call(&c, "window.rename", json!({"window": new_wid, "name": "logs"}));
    e.wait(&c, "tab title follows a rename", |p| (p["tabs"][0]["title"] == "logs").then_some(()));
    call(&c, "window.close", json!({"window": new_wid}));
    e.wait(&c, "tab removed", |p| (p["tabs"].as_array()?.len() == 1).then_some(()));

    // Closing a pane from the app.
    e.act(&c, "close-pane", json!({}));
    e.wait(&c, "two panes left", |p| (p["panes"].as_object()?.len() == 2).then_some(()));
    let mut left = vec![];
    leaves(&first_session(&c)["windows"][0]["layout"], &mut left);
    assert_eq!(left.len(), 2);
}

#[test]
fn gui_p07_size_ownership_between_app_and_another_viewer() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, rx) = e.client();
    let ids = call(&c, "session.create", json!({}));
    let b = ids["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    // Someone looks: there are frames.
    let _screen = Screen::new(e.display);
    let app_size = e.wait(&c, "app owns the size", |p| {
        let pp = &p["panes"][&b];
        (pp["owner"].is_string() && pp["pty"] == json!([pp["cols"], pp["rows"]])).then(|| pp["pty"].clone())
    });
    // Another viewer takes the size.
    let sub = call(&c, "terminal.attach", json!({"block": b, "cols": 50, "rows": 12}))["sub"].clone();
    call(&c, "block.own", json!({"block": b, "mode": "take"}));
    call(&c, "terminal.resize", json!({"sub": sub, "cols": 50, "rows": 12}));
    let note = e.wait(&c, "app shows who sized it", |p| {
        let pp = &p["panes"][&b];
        (pp["pty"] == json!([50, 12])).then(|| pp["note"].as_str().unwrap_or("").to_string())
    });
    assert!(note.contains("sized 50×12 by another viewer"), "note: {note}");
    // And leaves it at that.
    std::thread::sleep(Duration::from_millis(500));
    let sub = e.probe(&c)["panes"][&b]["sub"].clone();
    std::thread::sleep(Duration::from_millis(700));
    let p = e.probe(&c);
    assert_eq!((&p["panes"][&b]["sub"], &p["panes"][&b]["pty"]), (&sub, &json!([50, 12])));
    // Typing in the app takes the size back.
    e.act(&c, "test-type", json!({"text": "x"}));
    e.wait(&c, "app owns the size again", |p| (p["panes"][&b]["pty"] == app_size && p["panes"][&b]["note"] == "").then_some(()));
    drop(rx);
}

#[test]
fn gui_p10_reconnect_resumes_and_reports_unconfirmed_input() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({}));
    let b = ids["block"].as_str().unwrap().to_string();
    // Connect through a proxy process so the link can be cut while the server lives.
    let host = format!("cmd:{} proxy", bin("hearth").display());
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    let app_pid = e.app.as_ref().unwrap().id();
    let proxy = || -> i32 {
        let out = Command::new("pgrep").args(["-P", &app_pid.to_string(), "-x", "hearth"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().expect("proxy process")
    };

    // 1. Plain link loss: output produced meanwhile arrives after resume.
    let px = proxy();
    unsafe { libc::kill(px, libc::SIGKILL) };
    let banner = e.wait(&c, "disconnect banner", |p| link_message(p, "Reconnecting"));
    assert!(banner.contains("Reconnecting"), "{banner}");
    send(&c, &b, "echo during-outage-$((3*3))");
    wait_server_text(&c, &b, "during-outage-9");
    e.wait(&c, "reconnected", |p| (p["connected"] == true && p["banner"].is_null() && p["panes"][&b]["sub"].is_u64()).then_some(()));
    assert_same_screen(&mut e, &c, &b);
    assert!(pane_text(&e.probe(&c), &b).contains("during-outage-9"));

    // A move of the mouse is no input that was lost.
    let px = proxy();
    e.act(&c, "test-type", json!({"text": "\u{1b}[<35;4;5M", "delay_ms": 400}));
    std::thread::sleep(Duration::from_millis(100));
    unsafe { libc::kill(px, libc::SIGSTOP) };
    std::thread::sleep(Duration::from_millis(600));
    unsafe { libc::kill(px, libc::SIGKILL) };
    let banner = e.wait(&c, "disconnect banner", |p| link_message(p, "Reconnecting"));
    assert!(!banner.contains("not confirmed"), "{banner}");
    e.wait(&c, "reconnected", |p| (p["connected"] == true && p["banner"].is_null() && p["panes"][&b]["sub"].is_u64()).then_some(()));

    // 2. Input that was never acknowledged is reported, not resent.
    // The typing is scheduled in the app before the link freezes, and
    // happens while it is frozen, so no acknowledgement can come back.
    // The second is more than the link takes at once.
    for text in ["echo lost-input\r".to_string(), "lost-input ".repeat(30_000)] {
        let px = proxy();
        e.act(&c, "test-type", json!({"text": text, "delay_ms": 600}));
        std::thread::sleep(Duration::from_millis(150));
        unsafe { libc::kill(px, libc::SIGSTOP) };
        std::thread::sleep(Duration::from_millis(900));
        unsafe { libc::kill(px, libc::SIGKILL) };
        let banner = e.wait(&c, "unconfirmed-input banner", |p| link_message(p, "not confirmed"));
        assert!(banner.contains(&b), "{banner}");
        let note = e.wait(&c, "reconnected with a pane warning", |p| {
            (p["connected"] == true && p["panes"][&b]["sub"].is_u64()).then(|| p["panes"][&b]["note"].as_str().unwrap_or("").to_string())
        });
        assert!(note.contains("not confirmed"), "{note}");
        // Which it does not do by itself, nor with the mouse.
        e.act(&c, "test-type", json!({"text": "\u{1b}[I"}));
        e.act(&c, "test-type", json!({"text": "\u{1b}[<35;4;5M"}));
        std::thread::sleep(Duration::from_millis(300));
        let p = e.probe(&c);
        assert!(p["panes"][&b]["note"].as_str().unwrap().contains("not confirmed"), "{}", p["panes"][&b]);
        assert!(!server_text(&c, &b).contains("lost-input"), "unacknowledged input must not be replayed");
        // The warning clears once the user types again. The shell took the
        // reports for letters.
        e.act(&c, "test-type", json!({"text": "\u{15}echo ok-$((5+5))\r"}));
        wait_server_text(&c, &b, "ok-10");
        e.wait(&c, "warning cleared", |p| (p["panes"][&b]["note"] == "").then_some(()));
    }
}

#[test]
fn gui_typing_before_the_other_host_answers_opens_no_menu() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    // A login that takes its time.
    let slow = e.dir.join("slow.sh");
    std::fs::write(&slow, format!("sleep 2; exec {} proxy\n", bin("hearth").display())).unwrap();
    let screen = Screen::new(e.display);
    let (up, tab, enter, escape) = (0xff52, 0xff09, 0xff0d, 0xff1b);
    // A command, the last one again, a completed name, and the palette left.
    for (i, keys) in [vec![('l' as u32, 0), (enter, 0)], vec![(up, 0), (enter, 0)], vec![('c' as u32, 0), (tab, 0), ('x' as u32, 0), (enter, 0)], vec![('P' as u32, CTRL | SHIFT), (escape, 0), (enter, 0)]].into_iter().enumerate() {
        e.start_app(&["--remote-control", "--host", &format!("cmd:sh {}", slow.display())]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while screen.shown().is_empty() {
            assert!(Instant::now() < deadline, "no window");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(400));
        for (key, mods) in keys {
            screen.key(key, mods);
            std::thread::sleep(Duration::from_millis(150));
        }
        e.wait_app(&c);
        e.wait(&c, &format!("attached, {i}"), |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
        screen.text(&format!("here{i}\n"));
        wait_server_text(&c, &b, &format!("here{i}"));
        assert_eq!(call(&c, "session.list", json!({})).as_array().unwrap().len(), 1);
        e.stop_app();
    }
}

#[test]
fn gui_what_is_typed_into_a_new_tab_at_once_arrives() {
    let mut e = Env::new(None);
    e.start_app(&["--remote-control"]);
    wait_for_file(&e.sock());
    let (c, _rx) = e.client();
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, x)| x["sub"].is_u64()).map(|(k, _)| k.clone()));
    let (mut known, mut early) = (vec![b], 0);
    for _ in 0..5 {
        e.act(&c, "new-tab", json!({}));
        let (new, waits) = e.wait(&c, "the new pane", |p| p["panes"].as_object()?.iter().find(|(k, _)| !known.contains(k)).map(|(k, v)| (k.clone(), v["sub"].is_null())));
        early += waits as u32;
        e.act(&c, "test-type", json!({"text": "echo early-"}));
        e.act(&c, "test-type", json!({"text": "$((40+2))"}));
        e.act(&c, "test-type", json!({"text": "\r"}));
        wait_server_text(&c, &new, "early-42");
        known.push(new);
    }
    assert!(early > 0, "every pane was attached at once, so this shows nothing");
}

/// The panes that a zoomed one hides get the new size of the letters too.
#[test]
fn gui_letters_made_larger_while_a_pane_is_zoomed_leave_the_others_whole() {
    let mut e = Env::new(Some("hearth.set{ font = 'monospace 12' }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    // The two are of the same height, so have the same number of rows.
    let sized = |p: &Value, font: f64| {
        let (a, b) = (&p["panes"][&a], &p["panes"][&b]);
        let ok = |x: &Value| x["mapped"] == true && x["pty"] == json!([x["cols"], x["rows"]]) && x["font_scale"].as_f64().is_some_and(|f| (f - font).abs() < 0.01);
        (ok(a) && ok(b) && a["rows"] == b["rows"]).then(|| a["rows"].as_u64()).flatten()
    };
    let before = e.wait(&c, "both", |p| sized(p, 1.0));
    let zoomed = |p: &Value| (p["panes"][&a]["mapped"] == false && p["panes"][&b]["mapped"] == true).then_some(());
    e.act(&c, "zoom", json!({}));
    e.wait(&c, "zoomed", zoomed);
    e.act(&c, "font-bigger", json!({}));
    e.act(&c, "font-bigger", json!({}));
    let scale = e.wait(&c, "larger letters", |p| p["panes"][&b]["font_scale"].as_f64().filter(|f| *f > 1.1));
    e.act(&c, "zoom", json!({}));
    let larger = e.wait(&c, "both with larger letters", |p| sized(p, scale));
    assert!(larger < before, "{larger} of {before}");
    // And those of another font.
    e.act(&c, "zoom", json!({}));
    e.wait(&c, "zoomed again", zoomed);
    std::fs::write(e.dir.join("cfg/config.lua"), "hearth.set{ font = 'monospace 18' }").unwrap();
    e.act(&c, "reload-config", json!({}));
    e.wait(&c, "the font", |p| (p["panes"][&b]["font"] == "monospace 18").then_some(()));
    e.act(&c, "zoom", json!({}));
    let largest = e.wait(&c, "both with the other font", |p| sized(p, scale));
    assert!(largest < larger, "{largest} of {larger}");
}

#[test]
fn gui_a_font_that_is_not_installed_gives_a_monospace_one() {
    let mut e = Env::new(Some("hearth.set{ font = 'Monospace 13' }\n"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let cell = |p: &Value| p["panes"][&b]["cell"].clone();
    let mono = e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then(|| cell(p)));
    for font in ["No Such Font Anywhere 13", "13"] {
        std::fs::write(e.dir.join("cfg/config.lua"), format!("hearth.set{{ font = '{font}' }}")).unwrap();
        call(&c, "config.reload", json!({}));
        let set = if font == "13" { "monospace 13" } else { "No Such Font Anywhere,monospace 13" };
        let got = e.wait(&c, "the new font", |p| (p["panes"][&b]["font"] == set).then(|| cell(p)));
        assert_eq!(got, mono, "{font}");
    }
}

#[test]
fn gui_what_is_typed_right_after_a_new_or_other_pane_goes_there() {
    let mut e = Env::new(Some(
        "hearth.bind('alt+n', 'new-tab') hearth.bind('alt+s', 'split-right') hearth.bind('alt+h', 'focus-left') hearth.bind('alt+l', 'focus-right') hearth.bind('alt+p', 'prev-tab') hearth.bind('alt+m', 'new-session') hearth.bind('alt+o', 'own') hearth.action{ name = 'own', run = function(_, ctx) hearth.api.terminal_send_text{ block = ctx.block, text = 'OWN' } end }",
    ));
    // A name or a directory in the prompt could have the letters looked for.
    std::fs::write(e.dir.join("home/.bashrc"), "PS1='$ '\n").unwrap();
    e.start_daemon();
    let (c, _rx) = e.client();
    let first = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let _link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&first]["focused"] == true && p["panes"][&first]["sub"].is_u64()).then_some(()));
    // A key, and what follows it before the server can have answered.
    let keys = |chords: &str, text: &str| {
        let mut all: Vec<(u32, i32)> = chords.chars().map(|k| (k as u32, ALT)).collect();
        all.extend(text.chars().map(|k| (k as u32, 0)));
        screen.typed_at_once(&all);
    };
    let screens = || {
        let view = call(&c, "session.bootstrap", json!({"subscribe": false}));
        let blocks = view["sessions"].as_array().unwrap().iter().flat_map(|s| s["blocks"].as_object().unwrap().keys().cloned()).collect::<Vec<_>>();
        blocks.into_iter().map(|b| (b.clone(), server_text(&c, &b))).collect::<HashMap<_, _>>()
    };
    let shows = |text: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let all = screens();
            let at: Vec<&String> = all.iter().filter(|(_, t)| t.contains(text)).map(|(b, _)| b).collect();
            if let [b] = at[..] {
                return b.clone();
            }
            assert!(Instant::now() < deadline, "{text} is not in one pane: {all:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    keys("n", "tabbed");
    let left = shows("tabbed");
    keys("s", "middle");
    let mid = shows("middle");
    // Two of them: the second one splits the pane the first one makes. Little
    // text, or it wraps there: what is typed before the shell runs is in front
    // of the prompt, and bash then wraps in another place than the terminal.
    keys("ss", "zx");
    let right = shows("zx");
    assert_eq!([&first, &left, &mid, &right].into_iter().collect::<HashSet<_>>().len(), 4);
    keys("hh", "back");
    assert_eq!(shows("back"), mid);
    keys("l", "on");
    keys("l", "qj");
    assert_eq!(shows("qj"), right);
    // Nothing there: it stays where it is.
    keys("l", "vk");
    assert_eq!(shows("vk"), right);
    assert_eq!(server_text(&c, &first).trim(), "");
    // On to a new tab and back from it.
    keys("np", "wq");
    assert_eq!(shows("wq"), right);
    // Keys that are no letters wait as well.
    screen.typed_at_once(&[('n' as u32, ALT), ('a' as u32, 0), (0xff51, 0), ('X' as u32, 0), ('q' as u32, 0)]);
    let arrow = shows("Xq");
    assert!(![&first, &left, &mid, &right].contains(&&arrow));
    for (b, text) in screens() {
        assert!(b == arrow || !text.contains("[D"), "{b}: {text}");
    }
    // The tab bar's own keys wait too: to the first tab, and round to it.
    screen.typed_at_once(&[('n' as u32, ALT), ('1' as u32, ALT), ('f' as u32, 0), ('g' as u32, 0)]);
    assert_eq!(shows("fg"), first);
    screen.typed_at_once(&[('n' as u32, ALT), (0xff09, CTRL), ('u' as u32, 0), ('y' as u32, 0)]);
    assert_eq!(shows("uy"), first);
    // One that leads nowhere does nothing.
    screen.typed_at_once(&[('h' as u32, ALT), ('0' as u32, ALT), ('i' as u32, 0), ('k' as u32, 0)]);
    assert_eq!(shows("uyik"), first);
    // Not into the find bar, where the keyboard is.
    screen.key('F' as u32, CTRL | SHIFT);
    e.wait(&c, "the find bar", |p| (p["find"]["focused"] == true).then_some(()));
    keys("n", "jw");
    assert_ne!(shows("jw"), first);
    // An action of one's own is for the new pane as well.
    keys("no", "vt");
    assert_eq!(shows("OWN"), shows("vt"));
    // But it stays there when there is no pane to go to: Enter would run what
    // is in the shell.
    screen.key('F' as u32, CTRL | SHIFT);
    e.wait(&c, "the find bar again", |p| (p["find"]["focused"] == true).then_some(()));
    screen.key('h' as u32, ALT);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(e.probe(&c)["find"]["focused"], true);
    screen.key(0xff1b, 0);
    e.wait(&c, "the find bar gone", |p| (p["find"]["open"] == false).then_some(()));
    screen.typed_at_once(&[('1' as u32, ALT)]);
    keys("m", "session");
    let other = shows("session");
    let views = call(&c, "session.bootstrap", json!({"subscribe": false}))["sessions"].clone();
    assert!(views[1]["blocks"][&other].is_object(), "{views}");
}

#[test]
fn gui_two_windows_do_not_take_back_each_others_notifications() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--session", "s1"]);
    e.wait_app(&c);
    let apps = || call(&c, "client.list", json!({})).as_array().unwrap().iter().filter(|x| x["kind"] == "app").map(|x| x["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let first = apps()[0].clone();
    e.act(&c, "new-window", json!({}));
    let deadline = Instant::now() + Duration::from_secs(10);
    let second = loop {
        if let Some(a) = apps().into_iter().find(|a| *a != first) {
            break a;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    };
    let at = |app: &str, action: &str, args: Value| call(&c, "client.action", json!({"client": app, "action": action, "args": args}));
    let probe = e.dir.join("probe.json");
    let told = |b: &str, want: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            at(&first, "probe", json!({"nonce": 0}));
            std::thread::sleep(Duration::from_millis(100));
            let p: Value = std::fs::read_to_string(&probe).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            if p["notified"].as_array().is_some_and(|n| n.iter().any(|n| n.as_str().unwrap().starts_with(&format!("{b}: ")) && n.as_str().unwrap().ends_with(want))) {
                return;
            }
            assert!(Instant::now() < deadline, "{b}: {} is not {want}", p["notified"]);
        }
    };
    for _ in 0..4 {
        let script = "read x; printf '\\033]7501;state=blocked\\033\\\\'; read x; printf '\\033]7501;state=done\\033\\\\'; read x";
        let ids = call(&c, "session.create", json!({"command": ["sh", "-c", script]}));
        let (s, b) = (ids["session"].clone(), ids["block"].as_str().unwrap().to_string());
        // Out of sight, also for the window that comes to its session.
        let w = call(&c, "window.create", json!({"session": s, "command": ["cat"]}))["window"].clone();
        call(&c, "window.select", json!({"window": w}));
        let next = || call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
        next();
        told(&b, "needs your attention");
        at(&second, "switch-session-to", json!({"session": s}));
        std::thread::sleep(Duration::from_millis(500));
        next();
        told(&b, "is done");
        std::thread::sleep(Duration::from_millis(300));
        told(&b, "is done");
    }
}

/// The last words of a server that is gone, heard late by one window, are not
/// taken for those of the new one.
#[test]
fn gui_a_window_that_hears_of_a_restart_late_does_not_silence_notifications() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let s = call(&c, "session.create", json!({"command": ["cat"]}))["session"].clone();
    let (pids, login) = (e.dir.join("pids"), e.dir.join("login.sh"));
    std::fs::write(&login, format!("echo $$ >> {}; exec {} proxy --no-start\n", pids.display(), bin("hearth").display())).unwrap();
    e.start_app(&["--remote-control", "--host", &format!("cmd:sh {}", login.display())]);
    e.wait_app(&c);
    e.act(&c, "new-window", json!({}));
    let late = wait_line(&pids, 2);
    let apps = |c: &Client| call(c, "client.list", json!({})).as_array().unwrap().iter().filter(|x| x["kind"] == "app").count();
    let both = |c: &Client| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while apps(c) < 2 {
            assert!(Instant::now() < deadline, "not both windows are there");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    both(&c);
    unsafe { libc::kill(late, libc::SIGSTOP) };
    for i in 0..200 {
        call(&c, "session.rename", json!({"session": s, "name": format!("n{i}")}));
    }
    std::thread::sleep(Duration::from_millis(500));
    drop(c);
    kill(&mut e.daemon.take().unwrap());
    e.start_daemon();
    let (c, _rx) = e.client();
    e.wait_app(&c);
    unsafe { libc::kill(late, libc::SIGCONT) };
    both(&c);
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "printf '\\033]7501;state=blocked\\033\\\\'; read x"]}))["block"].as_str().unwrap().to_string();
    e.wait(&c, "the question", |p| p["notified"].as_array()?.iter().any(|n| n.as_str().unwrap().starts_with(&format!("{b}: "))).then_some(()));
}

#[test]
fn gui_the_keyboard_is_back_where_it_was_when_the_next_tab_ends() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["cat"]}));
    let left = ids["block"].as_str().unwrap().to_string();
    let right = call(&c, "block.split", json!({"block": left, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&right]["focused"] == true && p["panes"][&right]["sub"].is_u64()).then_some(()));
    // The find bar left open, and a new tab from there.
    screen.key('F' as u32, CTRL | SHIFT);
    e.wait(&c, "the find bar", |p| (p["find"]["open"] == true).then_some(()));
    e.act(&c, "new-tab", json!({}));
    let new = e.wait(&c, "the new tab", |p| p["panes"].as_object()?.iter().find(|(k, v)| **k != left && **k != right && v["focused"] == true && v["sub"].is_u64()).map(|(k, _)| k.clone()));
    call(&c, "block.close", json!({"block": new}));
    e.wait(&c, "the first tab", |p| (p["tabs"].as_array()?.len() == 1).then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    screen.text("here");
    wait_server_text(&c, &right, "here");
    assert_eq!(server_text(&c, &left).trim(), "");
}

#[test]
fn gui_enter_ends_a_name_or_an_argument() {
    let mut e = Env::new(Some(
        "hearth.bind('alt+r', 'rename-tab') hearth.action{ name = 'greet', args = { { name = 'who', type = 'string', required = true } }, run = function(a, ctx) hearth.call('session.rename', { session = ctx.session, name = 'hi-' .. a.who }) end } hearth.bind('alt+g', 'greet')",
    ));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then_some(()));
    let session = || call(&c, "session.bootstrap", json!({"subscribe": false}))["sessions"][0].clone();
    for (key, get, want) in [('r', "/windows/0/name", "nn"), ('g', "/name", "hi-nn")] {
        screen.key(key as u32, ALT);
        e.wait(&c, "the dialog", |p| (p["dialog"] == true).then_some(()));
        std::thread::sleep(Duration::from_millis(500));
        for k in ['n' as u32, 'n' as u32, 0xff0d, 'Z' as u32, 'Z' as u32] {
            screen.key(k, 0);
            std::thread::sleep(Duration::from_millis(60));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session().pointer(get).and_then(|v| v.as_str()).is_some_and(|n| n.contains("nn")) {
            assert!(Instant::now() < deadline, "{}", session());
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(session().pointer(get).unwrap(), want);
        e.wait(&c, "the dialog gone", |p| (p["dialog"] == false).then_some(()));
    }
}

#[test]
fn gui_alt_and_a_digit_is_for_the_tabs_when_there_are_some() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then_some(()));
    // With a single one the program gets it.
    screen.key('1' as u32, ALT);
    screen.text("a");
    wait_server_text(&c, &b, "^[1a");
    call(&c, "window.create", json!({"session": ids["session"], "command": ["cat"]}));
    e.wait(&c, "two tabs", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    // Not the number of the tab shown, or of none: a shell takes it for "so
    // many times" and repeats the next letter.
    for (key, letter) in [('1', "b"), ('5', "c")] {
        screen.key(key as u32, ALT);
        screen.text(letter);
    }
    wait_server_text(&c, &b, "^[1abc");
}

#[test]
fn gui_copied_text_outlives_the_pane_it_came_from() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"command": ["sh", "-c", "echo; echo first second; exec cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&a]["sub"].is_u64() && p["panes"][&a]["focused"] == true).then_some(()));
    wait_server_text(&c, &a, "second");
    std::thread::sleep(Duration::from_millis(300));
    let window = screen.shown()[0].0;
    let mut wrong = vec![];
    let mut is = |e: &mut Env, what: &str, want: &str| {
        let n = e.probe(&c)["log"].as_array().unwrap().len();
        e.act(&c, "test-clipboard", json!({}));
        let got = e.wait(&c, "an answer", |p| p["log"].as_array()?.iter().skip(n).find_map(|l| l.as_str()?.strip_prefix("clipboard=").map(String::from)));
        if got != want {
            wrong.push(format!("{what}: {got:?}"));
        }
    };
    let copy = |e: &mut Env, pane: &str, col: i64, word: &str| {
        let p = e.probe(&c);
        screen.click(window, cell_at(&p, pane, col, 1), 1, 0);
        screen.click(window, cell_at(&p, pane, col, 1), 1, 0);
        e.wait(&c, "selected", |p| (p["panes"][pane]["selection"] == word).then_some(()));
        screen.key('C' as u32, CTRL | SHIFT);
        std::thread::sleep(Duration::from_millis(300));
    };
    copy(&mut e, &a, 2, "first");
    is(&mut e, "copied", "first");
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": ["sh", "-c", "echo; echo third; exec cat"]}))["block"].as_str().unwrap().to_string();
    e.wait(&c, "split", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    is(&mut e, "after a split", "first");
    copy(&mut e, &a, 8, "second");
    e.act(&c, "zoom", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    is(&mut e, "after zooming", "second");
    e.act(&c, "zoom", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    copy(&mut e, &b, 2, "third");
    call(&c, "block.close", json!({"block": b}));
    e.wait(&c, "closed", |p| p["panes"][&b].is_null().then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    is(&mut e, "after closing its pane", "third");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn gui_a_tab_is_named_after_the_pane_worked_in() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"command": ["sh", "-c", "printf '\\033]0;mine\\007'; exec cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let named = |p: &Value, name: &str| (p["tabs"][0]["title"].as_str()? == name).then_some(());
    e.wait(&c, "its name", |p| named(p, "mine"));
    // As `hearth split` does: the keyboard stays.
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": ["sh", "-c", "printf '\\033]0;other\\007'; exec cat"]}))["block"].as_str().unwrap().to_string();
    e.wait(&c, "the other's title", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    let p = e.probe(&c);
    assert!(p["focused"] == a.as_str() && named(&p, "mine").is_some(), "{} {}", p["focused"], p["tabs"]);
    let p = e.wait(&c, "laid out", |p| (p["panes"][&b]["cols"].as_u64() > Some(20)).then(|| p.clone()));
    screen.click(screen.shown()[0].0, cell_at(&p, &b, 5, 5), 1, 0);
    e.wait(&c, "the other's name", |p| named(p, "other"));
}

#[test]
fn gui_what_is_typed_right_after_opening_find_arrives() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then_some(()));
    for _ in 0..10 {
        screen.typed_at_once(&[('F' as u32, CTRL | SHIFT), ('a' as u32, 0), ('b' as u32, 0), ('c' as u32, 0)]);
        e.wait(&c, "the last letter", |p| p["find"]["text"].as_str().filter(|t| t.ends_with('c')).map(|_| ()));
        assert_eq!(e.probe(&c)["find"]["text"], "abc");
        screen.key(0xff1b, 0);
        e.wait(&c, "the bar gone", |p| (p["find"]["open"] == false).then_some(()));
        std::thread::sleep(Duration::from_millis(400));
    }
    assert_eq!(pane_text(&e.probe(&c), &b).trim(), "", "typed into the terminal");
}

#[test]
fn gui_text_selected_while_a_program_prints_stays_selected() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let script = json!(["sh", "-c", "i=0; while sleep 0.2; do i=$((i+1)); [ -e \"$HOME/quiet\" ] || echo line-$i; done"]);
    let ids = call(&c, "session.create", json!({"command": script}));
    let b = ids["block"].as_str().unwrap().to_string();
    call(&c, "window.create", json!({"session": ids["session"], "command": ["cat"]}));
    call(&c, "window.select", json!({"window": ids["window"]}));
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["focused"] == true && pane_text(p, &b).lines().count() > 12).then_some(()));
    let w = screen.shown()[0].0;
    let p = e.probe(&c);
    let path: Vec<(i32, i32)> = [(1, 2), (3, 3), (4, 4), (5, 6), (4, 7)].iter().map(|(x, y)| cell_at(&p, &b, *x, *y)).collect();
    let lines = |p: &Value| p["panes"][&b]["selection"].as_str().map_or(0, |t| t.trim_end().lines().count());
    // A line printed right before the mouse moves may still take the selection
    // away, in any VTE window: not each time.
    let mut kept = [0; 3];
    for _ in 0..5 {
        screen.drag_slowly(w, &path, 0, true);
        kept[0] += (lines(&e.probe(&c)) == 6) as u32;
        screen.drag_slowly(w, &[path[4], cell_at(&p, &b, 4, 9)], SHIFT, true);
        kept[1] += (lines(&e.probe(&c)) > 0) as u32;
        // Whole lines, by a triple click that is dragged on.
        std::thread::sleep(Duration::from_millis(600));
        screen.click(w, path[0], 1, 0);
        screen.click(w, path[0], 1, 0);
        screen.drag_slowly(w, &path, 0, true);
        kept[2] += (lines(&e.probe(&c)) == 6) as u32;
        std::thread::sleep(Duration::from_millis(600));
    }
    assert!(kept.iter().all(|n| *n >= 3), "{kept:?}");
    // What was printed meanwhile is there, also when the tab goes away with
    // the button down.
    screen.drag_slowly(w, &path, 0, false);
    screen.key(0xff09, CTRL);
    e.wait(&c, "the other tab", |p| (p["panes"][&b]["mapped"] == false).then_some(()));
    std::fs::write(e.dir.join("home/quiet"), "").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let last = server_text(&c, &b).trim_end().lines().last().unwrap().to_string();
    e.wait(&c, "all of it", |p| (pane_text(p, &b).trim_end().lines().last() == Some(&last)).then_some(()));
}

#[test]
fn gui_find_survives_a_zoom_from_outside() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let script = json!(["sh", "-c", "echo MARK one; echo MARK two; exec cat"]);
    let a = call(&c, "session.create", json!({"command": script}))["block"].as_str().unwrap().to_string();
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": script}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["focused"] == true && pane_text(p, &b).contains("MARK two") && pane_text(p, &a).contains("MARK two")).then_some(()));
    screen.key('F' as u32, CTRL | SHIFT);
    e.wait(&c, "the find bar", |p| (p["find"]["focused"] == true).then_some(()));
    screen.text("MARK");
    e.wait(&c, "a match", |p| (p["panes"][&b]["selection"] == "MARK").then_some(()));
    call(&c, "block.zoom", json!({"block": a, "zoom": true}));
    e.wait(&c, "the zoom", |p| (p["panes"][&b]["mapped"] == false).then_some(()));
    // Enter finds in the pane that is shown now.
    screen.key(0xff0d, 0);
    e.wait(&c, "a match there", |p| (p["panes"][&a]["selection"] == "MARK").then_some(()));
    for action in ["copy", "select-all", "paste"] {
        e.act(&c, action, json!({}));
    }
    e.probe(&c);
}

#[test]
fn gui_a_pane_has_the_rows_of_the_server_after_a_full_screen_program() {
    // The older two are what `less` uses with TERM=rxvt, for one.
    for mode in [47, 1047, 1049] {
        rows_after_a_full_screen_program(mode);
    }
}

fn rows_after_a_full_screen_program(mode: u32) {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let long = "a-rather-long-command-line-that-will-wrap-when-the-pane-is-narrow-".repeat(2);
    let script = format!("read x; echo {}; printf '\\0337\\033[?{mode}h\\033[2J\\033[99;1Hstatus\\033[?{mode}l\\0338\\033]0;left\\007'; exec cat", &long[..100]);
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    e.wait(&c, "its output", |p| (p["panes"][&b]["title"] == "left" && pane_text(p, &b).contains("a-rather")).then_some(()));
    call(&c, "block.split", json!({"block": b, "direction": "right", "command": ["cat"]}));
    e.wait(&c, "narrow", |p| p["panes"][&b]["cols"].as_u64().filter(|n| *n < 60 && p["panes"][&b]["pty"][0] == *n).map(|_| ()));
    std::thread::sleep(Duration::from_millis(500));
    let p = e.probe(&c);
    assert_eq!(pane_text(&p, &b), server_text(&c, &b));
}

/// A way to the server that takes a moment each way, as one to another
/// computer does, and can be cut.
struct SlowLink(Arc<Mutex<Vec<UnixStream>>>);

impl SlowLink {
    fn new(at: PathBuf, server: PathBuf) -> SlowLink {
        let listener = UnixListener::bind(at).unwrap();
        let open = Arc::new(Mutex::new(vec![]));
        let all = open.clone();
        std::thread::spawn(move || {
            for near in listener.incoming().flatten() {
                let Ok(far) = UnixStream::connect(&server) else { continue };
                all.lock().unwrap().extend([near.try_clone().unwrap(), far.try_clone().unwrap()]);
                for (mut from, mut to) in [(near.try_clone().unwrap(), far.try_clone().unwrap()), (far, near)] {
                    std::thread::spawn(move || {
                        let mut buf = vec![0; 1 << 16];
                        while let Ok(n @ 1..) = from.read(&mut buf) {
                            std::thread::sleep(Duration::from_millis(50));
                            if to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        SlowLink(open)
    }

    fn cut(&self) {
        for s in self.0.lock().unwrap().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[test]
fn gui_a_full_screen_program_is_whole_after_a_lost_connection() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    // Scrollback first: the program does not show it, but it is there. It
    // draws once, as `less` does, and does not answer keys.
    let full = "seq 1 200; printf '\\033[?1049h\\033[H'; for i in $(seq 1 $(($(stty size | cut -d' ' -f1) - 1))); do echo row $i; done; printf 'status line'; exec cat";
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", format!("read x; {full}")]}))["block"].as_str().unwrap().to_string();
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    // Without someone looking there is one frame a second, too few to see the
    // banner come and go.
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    e.wait(&c, "the program", |p| pane_text(p, &b).contains("status line").then_some(()));
    assert_same_screen(&mut e, &c, &b);
    for _ in 0..2 {
        let rows = e.probe(&c)["panes"][&b]["rows"].clone();
        link.cut();
        std::thread::sleep(Duration::from_millis(400));
        e.wait(&c, "reconnected", |p| (p["connected"] == true && p["banner"].is_null() && p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["rows"] == rows).then_some(()));
        std::thread::sleep(Duration::from_millis(700));
        assert_same_screen(&mut e, &c, &b);
    }
}

#[test]
fn gui_what_is_typed_into_a_tab_not_looked_at_since_the_link_was_lost_arrives() {
    let mut e = Env::new(Some("hearth.bind('alt+p', 'prev-tab')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["cat"]}));
    let a = ids["block"].as_str().unwrap().to_string();
    let b = call(&c, "window.create", json!({"session": ids["session"], "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    let there = |p: &Value| (p["connected"] == true && p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(());
    let was = e.wait(&c, "attached", |p| there(p).map(|_| p["client_id"].clone()));
    link.cut();
    e.wait(&c, "back", |p| there(p).filter(|_| p["client_id"] != was));
    screen.typed_at_once(&[('p' as u32, ALT), ('x' as u32, 0), ('y' as u32, 0)]);
    wait_server_text(&c, &a, "xy");
}

#[test]
fn gui_a_tab_chosen_without_a_connection_is_the_one_shown_next_time() {
    let mut e = Env::new(Some("hearth.bind('alt+p', 'prev-tab')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["cat"]}));
    let (sid, first) = (ids["session"].as_str().unwrap().to_string(), ids["window"].clone());
    let b = call(&c, "window.create", json!({"session": sid, "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let at = e.dir.join("link.sock");
    let link = SlowLink::new(at.clone(), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", at.display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let active = || call(&c, "session.bootstrap", json!({"subscribe": false}))["sessions"][0]["active_window"].clone();
    assert!(active().is_string() && active() != first);
    // No way back until the tab is chosen.
    let away = e.dir.join("away.sock");
    std::fs::rename(&at, &away).unwrap();
    // Nobody answers there. Without it the proxy would start a server.
    let deaf = UnixListener::bind(&at).unwrap();
    link.cut();
    std::thread::sleep(Duration::from_millis(500));
    screen.key('p' as u32, ALT);
    std::thread::sleep(Duration::from_millis(500));
    assert!(active() != first, "the link is still there");
    std::fs::rename(&away, &at).unwrap();
    drop(deaf);
    let deadline = Instant::now() + Duration::from_secs(20);
    while active() != first {
        assert!(Instant::now() < deadline, "the server was not told");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn gui_a_link_that_dies_while_going_to_a_tab_and_back_ends_on_the_right_one() {
    let mut e = Env::new(Some("hearth.bind('alt+p', 'prev-tab') hearth.bind('alt+n', 'next-tab')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let sid = call(&c, "session.create", json!({"command": ["cat"]}))["session"].clone();
    let ids = call(&c, "window.create", json!({"session": sid, "command": ["cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let at = e.dir.join("link.sock");
    let link = SlowLink::new(at.clone(), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", at.display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    for i in 0..4 {
        e.wait(&c, "attached", |p| (p["connected"] == true && p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
        std::thread::sleep(Duration::from_millis(700));
        // It takes 50 ms each way: the server hears of the first, not of the
        // way back, and its answer is lost.
        screen.key('p' as u32, ALT);
        std::thread::sleep(Duration::from_millis(65));
        screen.key('n' as u32, ALT);
        std::thread::sleep(Duration::from_millis(10));
        link.cut();
        std::thread::sleep(Duration::from_millis(300));
        let deadline = Instant::now() + Duration::from_secs(20);
        while call(&c, "session.bootstrap", json!({"subscribe": false}))["sessions"][0]["active_window"] != ids["window"] {
            assert!(Instant::now() < deadline, "{i}: the server has the other tab");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn gui_a_session_asked_for_that_is_not_there_is_told() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"name": "work", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control", "--session", "wrok"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    e.wait(&c, "a word about it", |p| p["log"].as_array()?.iter().any(|l| l.as_str().unwrap().contains("There is no session 'wrok'")).then_some(()));
}

/// It would be lost.
#[test]
fn gui_a_session_chosen_without_a_connection_takes_no_typing() {
    let mut e = Env::new(Some("hearth.bind('alt+j', 'switch-session')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"name": "one", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let b = call(&c, "session.create", json!({"name": "two", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let at = e.dir.join("link.sock");
    let link = SlowLink::new(at.clone(), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", at.display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host, "--session", "one"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&a]["sub"].is_u64() && p["panes"][&a]["focused"] == true).then_some(()));
    // Down for good.
    std::fs::remove_file(&at).unwrap();
    // Nobody answers there. Without it the proxy would start a server.
    let _deaf = std::os::unix::net::UnixListener::bind(&at).unwrap();
    link.cut();
    e.wait(&c, "lost", |p| (p["connected"] == false).then_some(()));
    screen.key('j' as u32, ALT);
    e.wait(&c, "the list", |p| p["palette"].as_array().filter(|l| !l.is_empty()).map(|_| ()));
    screen.text("two\n");
    let p = e.wait(&c, "the other session", |p| p["panes"][&b].is_object().then(|| p.clone()));
    assert_eq!((&p["connected"], &p["panes"][&b]["input_enabled"]), (&json!(false), &json!(false)));
}

/// It never hears of a size that is back before it was told.
#[test]
fn gui_a_full_screen_program_is_whole_after_a_quick_shrink_and_back() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let full = "printf '\\033[?1049h\\033[H'; for i in $(seq 1 $(($(stty size | cut -d' ' -f1) - 1))); do echo row $i; done; printf 'status line'; exec cat";
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", format!("read x; {full}")]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    e.wait(&c, "the program", |p| pane_text(p, &b).contains("status line").then_some(()));
    // And a tab with old rows above and empty ones below: VTE drops empty rows
    // first, and pulls old ones back.
    let shell = call(&c, "window.create", json!({"session": "s1", "command": ["sh", "-c", "seq 1 100; printf '\\033[H\\033[J'; echo top; exec cat"]}))["block"].as_str().unwrap().to_string();
    for (b, action) in [(b, "prev-tab"), (shell, "next-tab")] {
        e.act(&c, action, json!({}));
        e.wait(&c, "that tab", |p| (p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then_some(()));
        std::thread::sleep(Duration::from_millis(500));
        for gap in [10, 20, 30, 10, 20, 30, 10, 20, 30] {
            for size in ['+', '0'] {
                screen.typed_at_once(&[(size as u32, CTRL)]);
                std::thread::sleep(Duration::from_millis(gap));
            }
            std::thread::sleep(Duration::from_millis(700));
            assert_same_screen(&mut e, &c, &b);
        }
    }
}

/// What the banner says is about the host the window is on.
#[test]
fn gui_another_host_does_not_get_the_banner_of_the_one_before() {
    let mut e = Env::new(Some("hearth.host{ name = 'gone', address = 'cmd:false' }\nhearth.host{ name = 'slow', address = 'cmd:sleep 100' }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "the hosts", |p| (p["hosts"].as_array()?.len() == 2).then_some(()));
    e.act(&c, "test-session-menu", json!({"row": "host:cmd:false"}));
    e.wait(&c, "the banner", |p| p["banner"].as_str().filter(|b| b.contains("cmd:false")).map(|_| ()));
    let at = |p: &Value| p["keyboard"].as_str().filter(|k| k.contains("session") || k.starts_with("host:")).map(String::from);
    // On a busy machine the click may come to nothing.
    for _ in 0..5 {
        screen.click(screen.shown()[0].0, (45, 48), 1, 0);
        std::thread::sleep(Duration::from_millis(1000));
        if at(&e.probe(&c)).is_some() {
            break;
        }
    }
    for _ in 0..8 {
        if e.wait(&c, "the menu", at) == "host:cmd:sleep 100" {
            break;
        }
        screen.key(0xff54, 0);
        std::thread::sleep(Duration::from_millis(200));
    }
    screen.key(0xff0d, 0);
    let p = e.wait(&c, "the other host", |p| (p["host"] == "cmd:sleep 100").then(|| p.clone()));
    std::thread::sleep(Duration::from_millis(500));
    let banner = e.probe(&c)["banner"].clone();
    assert!(banner.is_null(), "{banner}, first {}", p["banner"]);
}

#[test]
fn gui_typing_while_a_host_from_the_menu_logs_in_opens_no_menu() {
    let mut e = Env::new(None);
    let slow = e.dir.join("slow.sh");
    std::fs::write(&slow, format!("sleep 3; exec {} proxy\n", bin("hearth").display())).unwrap();
    let host = format!("cmd:sh {}", slow.display());
    std::fs::create_dir_all(e.dir.join("cfg")).unwrap();
    std::fs::write(e.dir.join("cfg/config.lua"), format!("hearth.host{{ name = 'far', address = '{host}' }}")).unwrap();
    e.start_daemon();
    let (c, _rx) = e.client();
    let create = || call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    // From a terminal, and from the page that says there is no session.
    for empty in [false, true] {
        let mut b = create();
        e.start_app(&["--remote-control"]);
        e.wait_app(&c);
        e.wait(&c, "the host", |p| (p["hosts"].as_array()?.len() == 1 && p["panes"][&b]["sub"].is_u64()).then_some(()));
        if empty {
            let id = call(&c, "session.list", json!({}))[0]["id"].clone();
            call(&c, "session.close", json!({"session": id}));
            e.wait(&c, "no session", |p| (p["stack"] == "empty").then_some(()));
        }
        let at = |p: &Value| p["keyboard"].as_str().filter(|k| k.contains("session") || k.starts_with("host:")).map(String::from);
        // On a busy machine the click may come to nothing.
        for _ in 0..5 {
            screen.click(screen.shown()[0].0, (45, 48), 1, 0);
            std::thread::sleep(Duration::from_millis(1000));
            if at(&e.probe(&c)).is_some() {
                break;
            }
        }
        for _ in 0..8 {
            if e.wait(&c, "the menu", at) == format!("host:{host}") {
                break;
            }
            screen.key(0xff54, 0);
            std::thread::sleep(Duration::from_millis(200));
        }
        screen.key(0xff0d, 0);
        std::thread::sleep(Duration::from_millis(500));
        if empty {
            b = create();
        }
        screen.text("git status\nls\n");
        // There the app takes no questions: the server says when it has come.
        let deadline = Instant::now() + Duration::from_secs(15);
        while !call(&c, "server.status", json!({}))["clients"].as_array().unwrap().iter().any(|c| c["kind"] == "app") {
            assert!(Instant::now() < deadline, "it did not come");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(1500));
        screen.text("here\n");
        wait_server_text(&c, &b, "here");
        assert_eq!(call(&c, "session.list", json!({})).as_array().unwrap().len(), 1);
        e.stop_app();
        let id = call(&c, "session.list", json!({}))[0]["id"].clone();
        call(&c, "session.close", json!({"session": id}));
    }
}

/// Keys, font and colors are this computer's.
#[test]
fn gui_reload_in_a_window_on_another_host_takes_this_computers_config() {
    let mut e = Env::new(Some("hearth.set{ font = 'monospace 12' }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control", "--host", &format!("cmd:{} proxy", bin("hearth").display())]);
    e.wait_app(&c);
    e.wait(&c, "the font", |p| (p["panes"][&b]["font"] == "monospace 12").then_some(()));
    std::fs::write(e.dir.join("cfg/config.lua"), "hearth.set{ font = 'monospace 15' }\nhearth.bind('ctrl+shift+1', 'split-down')").unwrap();
    e.act(&c, "reload-config", json!({}));
    e.wait(&c, "the warning", |p| p["log"].as_array()?.iter().any(|l| l.as_str().is_some_and(|l| l.contains("on this computer") && l.contains("ctrl+shift+1"))).then_some(()));
    e.wait(&c, "the new font", |p| (p["panes"][&b]["font"] == "monospace 15").then_some(()));
}

/// Waits for the so many-th line of a file: a process that a login started.
fn wait_line(path: &Path, n: usize) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let lines: Vec<i32> = std::fs::read_to_string(path).unwrap_or_default().lines().filter_map(|l| l.parse().ok()).collect();
        if lines.len() >= n {
            return lines[n - 1];
        }
        assert!(Instant::now() < deadline, "login {n} did not come: {lines:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Asked to, a window logs in anew at once: also while the link is silent and
/// not closed, as after sleep, and while a try hangs.
#[test]
fn gui_p10_reconnect_works_on_a_silent_link_and_a_hanging_try() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let (script, logins, hang) = (e.dir.join("login.sh"), e.dir.join("logins"), e.dir.join("hang"));
    std::fs::write(&script, format!("echo $$ >> {}\n[ -e {} ] && exec sleep 100\nexec env HEARTH_SOCKET={} {} proxy\n", logins.display(), hang.display(), e.sock().display(), bin("hearth").display())).unwrap();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &format!("cmd:sh {}", script.display())]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let ask = || {
        screen.key('P' as u32, CTRL | SHIFT);
        std::thread::sleep(Duration::from_millis(500));
        screen.text("Reconnect\n");
    };
    let first = wait_line(&logins, 1);
    // Right after it got in, asking would do nothing.
    std::thread::sleep(Duration::from_secs(2));
    unsafe { libc::kill(first, libc::SIGSTOP) };
    std::fs::write(&hang, "").unwrap();
    ask();
    wait_line(&logins, 2);
    std::fs::remove_file(&hang).unwrap();
    // Asked again at once: one login is enough. Later the try counts as hung.
    ask();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(std::fs::read_to_string(&logins).unwrap().lines().count(), 2);
    std::thread::sleep(Duration::from_secs(20));
    ask();
    wait_line(&logins, 3);
    unsafe { libc::kill(first, libc::SIGKILL) };
    // Asked once more just as it gets in.
    e.wait(&c, "connected", |p| (p["connected"] == true).then_some(()));
    call(&c, "client.action", json!({"action": "reconnect"}));
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(std::fs::read_to_string(&logins).unwrap().lines().count(), 3);
    e.wait(&c, "back", |p| (p["connected"] == true && p["banner"].is_null() && p["panes"][&b]["sub"].is_u64()).then_some(()));
    screen.text("again\n");
    wait_server_text(&c, &b, "again");
}

/// The link drops, the same terminal is used from a smaller window, the link is
/// back: what was printed for the other size is not drawn at this one.
#[test]
fn gui_p10_a_terminal_used_at_another_size_meanwhile_is_right_after_a_lost_link() {
    used_at_another_size(40, 12, "echo one two three four five six seven eight nine ten eleven twelve", "\u{1}\u{4}\u{4}\u{4}\u{4}printf '%s '\u{5}; echo; echo done\r");
    // As wide, with other rows: cleared, which leaves the history.
    used_at_another_size(0, 9, "printf '\\033[H\\033[2J'; echo; echo done", "\r");
}

/// `text` is typed there, and then `then`.
fn used_at_another_size(cols: u64, rows: u64, text: &str, then: &str) {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({}))["block"].as_str().unwrap().to_string();
    let at = e.dir.join("link.sock");
    let link = SlowLink::new(at.clone(), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", at.display(), bin("hearth").display());
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    let size = e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["owner"].is_string()).then(|| p["panes"][&b]["pty"].clone()));
    send(&c, &b, "seq 1 100; echo ready");
    wait_server_text(&c, &b, "ready");
    std::thread::sleep(Duration::from_millis(300));
    assert_same_screen(&mut e, &c, &b);
    let hidden = e.dir.join("away.sock");
    std::fs::rename(&at, &hidden).unwrap();
    let deaf = UnixListener::bind(&at).unwrap();
    link.cut();
    e.wait(&c, "lost", |p| (p["connected"] == false).then_some(()));
    let (o, _rx2) = e.client();
    let cols = if cols == 0 { size[0].as_u64().unwrap() } else { cols };
    let sub = call(&o, "terminal.attach", json!({"block": b, "cols": cols, "rows": rows}))["sub"].clone();
    call(&o, "block.own", json!({"block": b, "mode": "take"}));
    call(&o, "terminal.resize", json!({"sub": sub, "cols": cols, "rows": rows}));
    std::thread::sleep(Duration::from_millis(300));
    call(&o, "terminal.send_text", json!({"block": b, "text": text}));
    std::thread::sleep(Duration::from_millis(300));
    call(&o, "terminal.send_text", json!({"block": b, "text": then}));
    wait_server_text(&c, &b, "\ndone");
    drop(o);
    std::thread::sleep(Duration::from_millis(300));
    std::fs::rename(&hidden, &at).unwrap();
    drop(deaf);
    e.wait(&c, "back", |p| (p["connected"] == true && p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["pty"] == size).then_some(()));
    // An echo faster than the answer puts the look at the rows off to the next key.
    for key in ["w", "x", "y", "z"] {
        e.act(&c, "test-type", json!({"text": key}));
        std::thread::sleep(Duration::from_millis(400));
    }
    std::thread::sleep(Duration::from_millis(600));
    assert!(pane_text(&e.probe(&c), &b).trim_end().ends_with("wxyz"));
    assert_same_screen(&mut e, &c, &b);
}

/// `hearth attach` in a terminal like any other: at the end the prompt comes
/// back below what it shows, not over it.
#[test]
fn gui_attach_ends_below_what_it_shows() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let inner = call(&c, "session.create", json!({"command": ["sh", "-c", "seq -f 'IN-%g' 1 12; exec cat"]}))["block"].as_str().unwrap().to_string();
    let run = format!("read x; {} attach -t {inner}; echo OUT; exec cat", bin("hearth").display());
    let b = call(&c, "window.create", json!({"session": "s1", "command": ["sh", "-c", run]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    screen.text("\n");
    e.wait(&c, "the other terminal", |p| pane_text(p, &b).contains("IN-12").then_some(()));
    screen.key(']' as u32, CTRL);
    let text = e.wait(&c, "the end", |p| Some(pane_text(p, &b)).filter(|t| t.contains("OUT")));
    let rows: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(rows.windows(2).any(|w| w == [format!("[detached from {inner}]").as_str(), "OUT"]) && rows.last() == Some(&"OUT"), "{text}");
    let all = call(&c, "terminal.capture", json!({"block": b, "history": true}))["content"].as_str().unwrap().to_string();
    let kept: Vec<&str> = all.lines().filter(|l| l.starts_with("IN-")).collect();
    assert_eq!(kept, (1..=12).map(|i| format!("IN-{i}")).collect::<Vec<_>>());
}

/// Editors paint rows as wide as the pane, also when it has just got another
/// width. VTE keeps that such a row went on in the next one, and copies them as
/// one line.
#[test]
fn gui_rows_of_a_full_screen_program_stay_apart_when_its_width_changes() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    // Each time over what is there, for a width it saw a while ago. A long
    // first line takes two rows of the narrow pane.
    let program = "printf '\\033[?1049h'; while :; do s=$(stty size); w=${s#* }; i=1; [ $w -lt 90 ] && printf '\\033[H%-*s' $((w*2)) 'row 1' && i=3; while [ $i -le 9 ]; do printf '\\033[%d;1H%-*s' $i $w \"row $i\"; i=$((i+1)); sleep 0.01; done; done";
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", program]}))["block"].as_str().unwrap().to_string();
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "the program", |p| (p["panes"][&b]["focused"] == true && pane_text(p, &b).contains("row 9")).then_some(()));
    let apart = |e: &mut Env, what: &str| {
        std::thread::sleep(Duration::from_millis(1000));
        e.wait(&c, "whole rows", |p| pane_text(p, &b).contains("row 9").then_some(()));
        let text = pane_text(&e.probe(&c), &b);
        assert!(text.lines().all(|l| l.matches("row ").count() < 2), "joined, {what}: {text}");
    };
    for _ in 0..3 {
        e.act(&c, "split-right", json!({}));
        let other = e.wait(&c, "split", |p| p["focused"].as_str().filter(|f| *f != b).map(String::from));
        e.wait(&c, "narrow", |p| (p["panes"][&b]["cols"].as_i64()? < 70).then_some(()));
        apart(&mut e, "narrower");
        call(&c, "block.close", json!({"block": other}));
        e.wait(&c, "whole again", |p| (p["panes"][&b]["cols"].as_i64()? > 100).then_some(()));
        apart(&mut e, "wider");
    }
}

#[test]
fn gui_a_window_with_a_smaller_viewer_is_at_rest() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let sub = call(&c, "terminal.attach", json!({"block": b, "cols": 80, "rows": 12}))["sub"].clone();
    call(&c, "block.own", json!({"block": b, "mode": "take"}));
    call(&c, "terminal.resize", json!({"sub": sub, "cols": 80, "rows": 12}));
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let first = e.wait(&c, "attached", |p| p["panes"][&b]["sub"].as_u64());
    std::thread::sleep(Duration::from_millis(1000));
    let p = e.probe(&c);
    assert_eq!((p["panes"][&b]["sub"].as_u64(), &p["panes"][&b]["pty"]), (Some(first), &json!([80, 12])));
}

#[test]
fn gui_focus_reports_go_to_the_program_that_asked() {
    let mut e = Env::new(Some("hearth.bind('alt+n', 'next-tab') hearth.bind('alt+p', 'prev-tab')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "stty raw -echo; exec cat -v"]}));
    let plain = ids["block"].as_str().unwrap().to_string();
    let asks = call(&c, "window.create", json!({"session": ids["session"], "command": ["sh", "-c", "stty raw -echo; printf '\\033[?1004h'; exec cat -v"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let at = |e: &mut Env, b: &str| e.wait(&c, b, |p| (p["panes"][b]["sub"].is_u64() && p["panes"][b]["focused"] == true).then_some(()));
    at(&mut e, &asks);
    std::thread::sleep(Duration::from_millis(500));
    for _ in 0..2 {
        screen.key('p' as u32, ALT);
        at(&mut e, &plain);
        screen.key('n' as u32, ALT);
        at(&mut e, &asks);
    }
    wait_server_text(&c, &asks, "^[[O^[[I^[[O^[[I");
    assert_eq!(server_text(&c, &plain).trim(), "");
}

/// A session ends under the user's hands: what is typed next goes to no other
/// one, whether to its shell, to a program that waits there or to a button.
#[test]
fn gui_what_is_typed_when_a_session_ends_goes_to_no_other() {
    const ENTER: u32 = 0xff0d;
    let mut e = Env::new(Some("hearth.bind('alt+n', 'new-session')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let other = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&other]["focused"] == true).then_some(()));
    for find in [false, true] {
        let old = e.probe(&c)["focused"].clone();
        screen.key('n' as u32, ALT);
        let b = e.wait(&c, "a new session", |p| p["focused"].as_str().filter(|b| *b != old && *b != other && p["panes"][*b]["sub"].is_u64()).map(String::from));
        wait_server_text(&c, &b, "$");
        if find {
            screen.key('F' as u32, CTRL | SHIFT);
            e.wait(&c, "the find bar", |p| (p["find"]["focused"] == true).then_some(()));
            let id = e.probe(&c)["session"].clone();
            call(&c, "session.close", json!({"session": id}));
        } else {
            screen.key('d' as u32, CTRL);
            screen.key('d' as u32, CTRL);
        }
        screen.text("ls");
        screen.key(ENTER, 0);
        e.wait(&c, "the page without a session", |p| (p["stack"] == "empty").then_some(()));
        screen.text("rm");
        screen.key(ENTER, 0);
        std::thread::sleep(Duration::from_millis(700));
        let p = e.probe(&c);
        assert_eq!((&p["stack"], view(&c).as_array().unwrap().len(), server_text(&c, &other).trim()), (&json!("empty"), 1, ""), "find bar: {find}");
        // From there to the other one.
        screen.key('S' as u32, CTRL | SHIFT);
        e.wait(&c, "the list", |p| p["palette"].is_array().then_some(()));
        screen.key(ENTER, 0);
        e.wait(&c, "the other session", |p| (p["panes"][&other]["focused"] == true && p["panes"][&other]["sub"].is_u64()).then_some(()));
    }
    // A dialog that is open at that moment keeps the keyboard.
    let old = e.probe(&c)["focused"].clone();
    screen.key('n' as u32, ALT);
    let p = e.wait(&c, "a new session", |p| p["focused"].as_str().filter(|b| *b != old && p["panes"][*b]["sub"].is_u64()).map(|_| p.clone()));
    screen.key('P' as u32, CTRL | SHIFT);
    e.wait(&c, "the palette", |p| p["palette"].is_array().then_some(()));
    call(&c, "session.close", json!({"session": p["session"]}));
    e.wait(&c, "the page behind it", |p| (p["stack"] == "empty").then_some(()));
    screen.key(0xff1b, 0);
    e.wait(&c, "the palette closed by Escape", |p| (p["dialog"] == false).then_some(()));
    // The page is still there after a new connection.
    std::thread::sleep(Duration::from_secs(2));
    let was = e.probe(&c)["client_id"].clone();
    e.act(&c, "reconnect", json!({}));
    e.wait(&c, "a new connection", |p| (p["connected"] == true && p["client_id"] != was).then_some(()));
    screen.text("ls");
    screen.key(ENTER, 0);
    std::thread::sleep(Duration::from_millis(700));
    let p = e.probe(&c);
    assert_eq!((&p["stack"], view(&c).as_array().unwrap().len(), server_text(&c, &other).trim()), (&json!("empty"), 1, ""));
    screen.key('S' as u32, CTRL | SHIFT);
    e.wait(&c, "the list", |p| p["palette"].is_array().then_some(()));
    screen.key(ENTER, 0);
    e.wait(&c, "the other session", |p| (p["panes"][&other]["focused"] == true && p["panes"][&other]["sub"].is_u64()).then_some(()));
    screen.text("here");
    wait_server_text(&c, &other, "here");
}

/// The same when it ends while the link is down.
#[test]
fn gui_a_session_closed_while_the_link_is_down_is_not_replaced_by_another() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let other = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let mine = call(&c, "session.create", json!({"name": "mine", "command": ["cat"]}));
    let at = e.dir.join("link.sock");
    let link = SlowLink::new(at.clone(), e.sock());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &format!("unix:{}", at.display()), "--session", "mine"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][mine["block"].as_str().unwrap()]["sub"].is_u64()).then_some(()));
    let hidden = e.dir.join("away.sock");
    std::fs::rename(&at, &hidden).unwrap();
    link.cut();
    e.wait(&c, "lost", |p| (p["connected"] == false).then_some(()));
    call(&c, "session.close", json!({"session": mine["session"]}));
    std::fs::rename(&hidden, &at).unwrap();
    e.wait(&c, "back", |p| (p["connected"] == true).then_some(()));
    screen.text("ls\n");
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!((&e.probe(&c)["stack"], view(&c).as_array().unwrap().len(), server_text(&c, &other).trim()), (&json!("empty"), 1, ""));
}

/// The link takes nothing for a while during a large paste: the window goes on,
/// and all of it arrives in the end.
#[test]
fn gui_a_paste_into_a_slow_link_does_not_stop_the_window() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "stty raw -echo; echo ready; head -c 1000000 | tr -d x | wc -c; cat"]}))["block"].as_str().unwrap().to_string();
    let link = e.dir.join("link.sock");
    let (listener, server) = (UnixListener::bind(&link).unwrap(), e.sock());
    let (go, wait) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let (mut near, _) = listener.accept().unwrap();
        let mut far = UnixStream::connect(server).unwrap();
        let (mut from, mut to) = (far.try_clone().unwrap(), near.try_clone().unwrap());
        std::thread::spawn(move || std::io::copy(&mut from, &mut to));
        let _ = std::io::copy(&mut (&mut near).take(60_000), &mut far);
        let _ = wait.recv();
        let _ = std::io::copy(&mut near, &mut far);
    });
    e.start_app(&["--remote-control", "--host", &format!("unix:{}", link.display())]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && pane_text(p, &b).contains("ready")).then_some(()));
    e.act(&c, "test-type", json!({"block": b, "text": "x".repeat(999_999) + "y"}));
    for _ in 0..10 {
        let t0 = Instant::now();
        assert_eq!(e.probe(&c)["connected"], true);
        assert!(t0.elapsed() < Duration::from_secs(1), "the window stood still for {:?}", t0.elapsed());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!server_text(&c, &b).contains('1'));
    go.send(()).unwrap();
    wait_server_text(&c, &b, "1");
}

/// Pasting takes its time; what is typed after it does not overtake it.
#[test]
fn gui_what_is_typed_after_a_paste_comes_after_it() {
    let mut e = Env::new(Some("hearth.bind('alt+n', 'new-tab') hearth.bind('alt+v', 'paste')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"command": ["sh", "-c", "read x; printf '\\033]52;c;cGFzdGVk\\007'; exec cat"]}))["block"].as_str().unwrap().to_string();
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&a]["sub"].is_u64() && p["panes"][&a]["focused"] == true).then_some(()));
    screen.text("\n");
    e.wait(&c, "copied", |p| p["clipboard_note"].is_string().then_some(()));
    let v = ('v' as u32, ALT);
    screen.typed_at_once(&[v, ('1' as u32, 0), v, ('2' as u32, 0)]);
    wait_server_text(&c, &a, "pasted1pasted2");
    // And in a tab that is not there yet.
    screen.typed_at_once(&[('n' as u32, ALT), v, ('3' as u32, 0)]);
    std::thread::sleep(Duration::from_millis(150));
    screen.text("4");
    let b = e.wait(&c, "the tab", |p| p["focused"].as_str().filter(|b| *b != a).map(String::from));
    wait_server_text(&c, &b, "pasted34");
    drop(link);
}

#[test]
fn gui_a_question_answered_while_the_link_was_down_is_taken_back() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    let state = |s: &str| format!("printf '\\033]7501;state={s}\\033\\\\'; read x; ");
    let script = format!("read x; {}", ["blocked", "working", "blocked", "working", "blocked", "done"].map(state).concat());
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script]}))["block"].as_str().unwrap().to_string();
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host, "--session", "s1"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"].as_object().filter(|p| !p.is_empty())?.values().all(|p| p["sub"].is_u64()).then_some(()));
    let about = |p: &Value| p["notified"].as_array().unwrap().iter().filter_map(|n| n.as_str().unwrap().strip_prefix(&format!("{b}: ")).map(String::from)).collect::<Vec<_>>();
    let next = || call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    next();
    e.wait(&c, "the question", |p| about(p).iter().any(|n| n.contains("needs your attention")).then_some(()));
    link.cut();
    next();
    e.wait(&c, "taken back", |p| (p["connected"] == true && about(p).is_empty()).then_some(()));
    // One that came while it was down is told.
    link.cut();
    next();
    e.wait(&c, "a question from before", |p| (p["connected"] == true && about(p).iter().any(|n| n.contains("needs your attention"))).then_some(()));
    // So is one of a terminal that was not there before.
    link.cut();
    let new = call(&c, "session.create", json!({"command": ["sh", "-c", state("blocked")]}))["block"].as_str().unwrap().to_string();
    e.wait(&c, "a question from a new one", |p| p["notified"].as_array()?.iter().any(|n| n.as_str().unwrap().starts_with(&format!("{new}: "))).then_some(()));
    // What comes instead of a question stays.
    next();
    e.wait(&c, "answered", |p| about(p).is_empty().then_some(()));
    next();
    e.wait(&c, "another question", |p| about(p).iter().any(|n| n.contains("needs your attention")).then_some(()));
    next();
    e.wait(&c, "that it is done", |p| about(p).iter().any(|n| n.contains("is done")).then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    assert!(about(&e.probe(&c)).iter().any(|n| n.contains("is done")));
}

/// Typed for a pane that the server did not confirm yet: told as lost too.
#[test]
fn gui_what_is_typed_after_a_change_of_pane_on_a_dead_link_is_told_as_lost() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let (pids, login) = (e.dir.join("pids"), e.dir.join("login.sh"));
    std::fs::write(&login, format!("echo $$ >> {}; exec {} proxy\n", pids.display(), bin("hearth").display())).unwrap();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &format!("cmd:sh {}", login.display())]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let link = wait_line(&pids, 1);
    unsafe { libc::kill(link, libc::SIGSTOP) };
    screen.key(0xff51, ALT);
    screen.text("cd");
    std::thread::sleep(Duration::from_millis(500));
    unsafe { libc::kill(link, libc::SIGKILL) };
    let told = |p: &Value| p["log"].as_array().unwrap().iter().filter(|l| *l == "What you typed last was not sent").count();
    e.wait(&c, "a word about the letters", |p| (told(p) == 1).then_some(()));
    // In a tab that was not shown yet: it waits for the pane instead.
    let link = wait_line(&pids, 2);
    e.wait(&c, "attached again", |p| (p["connected"] == true && p["panes"][&b]["sub"].is_u64() && p["keyboard"] == "VteTerminal").then_some(()));
    call(&c, "window.create", json!({"session": view(&c)[0]["id"], "command": ["cat"]}));
    let p = e.wait(&c, "the other tab", |p| (p["tabs"].as_array()?.len() == 2).then(|| p.clone()));
    assert_eq!(told(&p), 1);
    unsafe { libc::kill(link, libc::SIGSTOP) };
    screen.key(0xff56, CTRL);
    screen.text("ef");
    std::thread::sleep(Duration::from_millis(500));
    unsafe { libc::kill(link, libc::SIGKILL) };
    e.wait(&c, "a word about these too", |p| (told(p) == 2).then_some(()));
    // Pasted is as good as typed.
    let link = wait_line(&pids, 3);
    e.wait(&c, "attached again", |p| (p["connected"] == true && p["keyboard"] == "VteTerminal").then_some(()));
    screen.key(0xff55, CTRL);
    e.wait(&c, "the first tab", |p| (p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then_some(()));
    unsafe { libc::kill(link, libc::SIGSTOP) };
    screen.key(0xff51, ALT);
    screen.key('V' as u32, CTRL | SHIFT);
    std::thread::sleep(Duration::from_millis(500));
    unsafe { libc::kill(link, libc::SIGKILL) };
    e.wait(&c, "a word about the paste", |p| (told(p) == 3).then_some(()));
    // Nothing typed, nothing said.
    let link = wait_line(&pids, 4);
    e.wait(&c, "attached again", |p| (p["connected"] == true && p["keyboard"] == "VteTerminal").then_some(()));
    unsafe { libc::kill(link, libc::SIGKILL) };
    wait_line(&pids, 5);
    let p = e.wait(&c, "attached again", |p| (p["connected"] == true && p["banner"].is_null()).then(|| p.clone()));
    assert_eq!(told(&p), 3, "{}", p["log"]);
}

#[test]
fn gui_the_place_in_the_scrollback_is_kept_over_a_lost_connection() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 500; exec cat"]}))["block"].as_str().unwrap().to_string();
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    let end = e.wait(&c, "attached", |p| p["panes"][&b]["scroll"].as_f64().filter(|s| *s > 400.0 && p["panes"][&b]["sub"].is_u64()));
    let full = e.probe(&c)["panes"][&b]["rows"].clone();
    e.act(&c, "find", json!({"text": "120"}));
    e.wait(&c, "the find bar has its rows", |p| (p["panes"][&b]["rows"] != full && p["panes"][&b]["pty"][1] == p["panes"][&b]["rows"]).then_some(()));
    let place = e.wait(&c, "scrolled up", |p| p["panes"][&b]["scroll"].as_f64().filter(|s| *s < end - 40.0));
    let rows = e.probe(&c)["panes"][&b]["rows"].clone();
    link.cut();
    std::thread::sleep(Duration::from_millis(400));
    e.wait(&c, "reconnected", |p| (p["connected"] == true && p["banner"].is_null() && p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["rows"] == rows).then_some(()));
    std::thread::sleep(Duration::from_millis(700));
    let after = e.probe(&c)["panes"][&b]["scroll"].as_f64().unwrap();
    assert!((after - place).abs() < 8.0, "was at {place}, now at {after}, the end is {end}");
}

#[test]
fn gui_the_keyboard_is_in_the_terminal_after_a_dialog_of_the_menu() {
    // The rows of the menu: Rename Tab, Command Palette. A display each: the
    // small client loses clicks after a first menu.
    for (row, answer) in [(145, "new name\n"), (196, "\u{1b}")] {
        let mut e = Env::new(None);
        e.start_daemon();
        let (c, _rx) = e.client();
        let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
        let screen = Screen::new(e.display);
        e.start_app(&["--remote-control"]);
        e.wait_app(&c);
        e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
        let (window, [_, _, w, _]) = screen.shown()[0];
        let deadline = Instant::now() + Duration::from_secs(10);
        let menu = loop {
            assert!(Instant::now() < deadline, "no menu");
            screen.click(window, (w - 160, 48), 1, 0);
            std::thread::sleep(Duration::from_millis(1000));
            if let Some(m) = screen.shown().into_iter().find(|s| s.0 != window && s.1[3] > 80) {
                break m;
            }
        };
        screen.click(menu.0, (menu.1[2] / 2, row), 1, 0);
        e.wait(&c, "the dialog", |p| (p["dialog"] == true).then_some(()));
        std::thread::sleep(Duration::from_millis(500));
        for ch in answer.chars() {
            screen.key(match ch { '\n' => 0xff0d, '\u{1b}' => 0xff1b, c => c as u32 }, 0);
        }
        e.wait(&c, "the terminal", |p| (p["dialog"] == false && p["panes"][&b]["focused"] == true).then_some(()));
        screen.text("here");
        wait_server_text(&c, &b, "here");
    }
}

#[test]
fn gui_looking_at_a_tab_takes_away_the_notifications_of_all_its_panes() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "read x; printf '\\033]7501;state=error:app=build\\033\\\\'; exec cat"]}));
    let left = ids["block"].as_str().unwrap().to_string();
    let right = call(&c, "block.split", json!({"block": left, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let other = call(&c, "window.create", json!({"session": ids["session"], "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "the other tab", |p| (p["panes"][&other]["sub"].is_u64() && p["panes"][&other]["focused"] == true).then_some(()));
    call(&c, "terminal.send_text", json!({"block": left, "text": "\r"}));
    let asked = |p: &Value| p["notified"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().starts_with(&format!("{left}: ")));
    e.wait(&c, "a notification", |p| asked(p).then_some(()));
    e.act(&c, "prev-tab", json!({}));
    e.wait(&c, "its tab", |p| (p["panes"][&right]["focused"] == true).then_some(()));
    e.wait(&c, "it is gone", |p| (!asked(p)).then_some(()));
}

#[test]
fn gui_a_form_runs_its_action_on_the_pane_it_was_opened_for() {
    let mut e = Env::new(Some("hearth.action{ name = 'greet', args = { { name = 'who', required = true } }, run = function(a, ctx) hearth.api.terminal_send_text{ block = ctx.block, text = 'hi-' .. a.who .. '\\n' } end }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let other = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let asked = call(&c, "block.split", json!({"block": other, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&asked]["sub"].is_u64() && p["panes"][&asked]["focused"] == true && p["config_loaded"] == true).then_some(()));
    e.act(&c, "greet", json!({}));
    e.wait(&c, "the form", |p| (p["dialog"] == true).then_some(()));
    call(&c, "block.zoom", json!({"block": other, "zoom": true}));
    e.wait(&c, "the zoom", |p| (p["focused"] == json!(other)).then_some(()));
    e.act(&c, "test-form", json!({"values": {"who": "you"}, "button": "Run"}));
    wait_server_text(&c, &asked, "hi-you");
    assert_eq!(server_text(&c, &other), "");
}

#[test]
fn gui_a_session_that_is_left_keeps_its_tab() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let cat = json!(["cat"]);
    let mut made = vec![];
    for _ in 0..2 {
        let first = call(&c, "session.create", json!({"command": cat}));
        let tabs: Vec<Value> = (0..7).map(|_| call(&c, "window.create", json!({"session": first["session"], "command": cat}))).collect();
        call(&c, "window.select", json!({"window": tabs[3]["window"]}));
        made.push((first["session"].clone(), tabs[3].clone()));
    }
    e.start_app(&["--remote-control", "--session", made[0].0.as_str().unwrap()]);
    e.wait_app(&c);
    for i in 0..6 {
        let (session, tab) = &made[i % 2];
        e.act(&c, "switch-session-to", json!({"session": session}));
        let b = tab["block"].as_str().unwrap();
        e.wait(&c, "its tab", |p| (p["session"] == *session && p["panes"][b]["sub"].is_u64() && p["panes"][b]["focused"] == true).then_some(()));
        for (session, tab) in &made {
            assert_eq!(call(&c, "session.view", json!({"session": session}))["active_window"], tab["window"], "switch {i}");
        }
    }
}

#[test]
fn gui_the_tab_bar_starts_at_the_tab_that_is_shown() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let cat = json!(["cat"]);
    let first = call(&c, "session.create", json!({"command": cat}));
    for _ in 0..12 {
        call(&c, "window.create", json!({"session": first["session"], "command": cat}));
    }
    call(&c, "window.select", json!({"window": first["window"]}));
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = first["block"].as_str().unwrap();
    e.wait(&c, "attached", |p| (p["panes"][b]["sub"].is_u64() && p["panes"][b]["focused"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    // The leftmost one in the bar.
    screen.click(screen.shown()[0].0, (70, 95), 1, 0);
    std::thread::sleep(Duration::from_millis(500));
    let p = e.probe(&c);
    let selected = p["tabs"].as_array().unwrap().iter().position(|t| t["selected"] == true);
    assert_eq!(selected, Some(0));
}

#[test]
fn gui_a_program_nobody_looks_at_asks_before_it_copies() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let first = call(&c, "session.create", json!({"command": ["sh", "-c", "read x; printf '\\033]52;c;%s\\a' $(printf from-hidden | base64); exec cat"]}));
    let b = first["block"].as_str().unwrap().to_string();
    let shown = call(&c, "window.create", json!({"session": first["session"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&shown]["sub"].is_u64() && p["panes"][&shown]["focused"] == true).then_some(()));
    let clipboard = |e: &mut Env, want: &str| {
        e.act(&c, "test-clipboard", json!({}));
        e.wait(&c, want, |p| p["log"].as_array()?.iter().rev().filter_map(|l| l.as_str()?.strip_prefix("clipboard=")).next().map(|l| assert_eq!(l, want)));
    };
    send(&c, &shown, "printf '\\033]52;c;%s\\a' $(printf from-shown | base64)");
    e.wait(&c, "copied", |p| p["clipboard_note"].as_str().filter(|s| s.contains(&shown)).map(|_| ()));
    clipboard(&mut e, "from-shown");
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    let asks = |p: &Value| p["toast"].as_str().is_some_and(|t| t.contains("wants to copy 11")).then_some(());
    e.wait(&c, "it asks", asks);
    clipboard(&mut e, "from-shown");
    // It stays, and holds up no other message.
    e.act(&c, "no-such-action", json!({}));
    e.wait(&c, "the other message", |p| p["toast"].as_str().is_some_and(|t| t.contains("no-such-action")).then_some(()));
    e.wait(&c, "it asks again", asks);
    e.act(&c, "test-copy-toast", json!({}));
    clipboard(&mut e, "from-hidden");
}

/// Whether the shell asked for pastes to be marked is known with the snapshot.
#[test]
fn gui_lines_pasted_into_a_tab_that_opens_are_not_run() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let first = call(&c, "session.create", json!({}));
    let b = first["block"].as_str().unwrap().to_string();
    let other = call(&c, "window.create", json!({"session": first["session"]}))["block"].as_str().unwrap().to_string();
    call(&c, "window.select", json!({"window": first["window"]}));
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    send(&c, &b, r"printf '\033]52;c;%s\007' $(printf 'echo o1-$((1+1))\necho o2-$((1+1))\n' | base64)");
    std::thread::sleep(Duration::from_millis(700));
    e.act(&c, "next-tab", json!({}));
    e.act(&c, "paste", json!({}));
    e.wait(&c, "the other tab", |p| p["panes"][&other]["sub"].is_u64().then_some(()));
    std::thread::sleep(Duration::from_millis(700));
    assert!(!server_text(&c, &other).contains("o1-2"), "{}", server_text(&c, &other));
    // Now they go in, and wait for Enter.
    e.act(&c, "paste", json!({}));
    wait_server_text(&c, &other, "echo o2-");
    assert!(!server_text(&c, &other).contains("o1-2"), "{}", server_text(&c, &other));
}

#[test]
fn gui_the_palette_runs_what_was_typed_however_fast() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    screen.key('P' as u32, CTRL | SHIFT);
    e.wait(&c, "palette", |p| p["palette"].is_array().then_some(()));
    // The entry has the keyboard once the dialog has opened.
    std::thread::sleep(Duration::from_millis(600));
    screen.text("split down");
    screen.key(0xff0d, 0);
    let p = e.wait(&c, "something ran", |p| (p["dialog"] == false && (p["panes"].as_object()?.len() == 2 || p["tabs"].as_array()?.len() == 2)).then(|| p.clone()));
    assert_eq!(p["tabs"].as_array().unwrap().len(), 1, "a new tab instead of a split");
}

#[test]
fn gui_a_click_on_the_shown_tab_leaves_the_keyboard_in_the_terminal() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let window = screen.shown()[0].0;
    for (n, button) in [(1, 1), (2, 3)] {
        screen.click(window, (300, 95), button, 0);
        std::thread::sleep(Duration::from_millis(300));
        screen.text(&format!("typed-{n}"));
        wait_server_text(&c, &b, &format!("typed-{n}"));
    }
}

/// The link-loss message. The app can reconnect and hide the banner before a
/// probe sees it, so also look in the log, which gets the same text.
fn link_message(p: &Value, needle: &str) -> Option<String> {
    let log = p["log"].as_array().into_iter().flatten().rev().filter_map(Value::as_str);
    p["banner"].as_str().into_iter().chain(log).find(|m| m.contains(needle)).map(String::from)
}

const CONFIG: &str = r#"
hearth.bind("ctrl+a c", "new-tab")
hearth.bind("ctrl+a r", "enter-mode", { args = { mode = "resize" } })
hearth.mode{ name = "resize", exclusive = true, bindings = { h = "grow-left", q = "exit-mode" } }
hearth.bind("ctrl+shift+r", "rename-to-x")
hearth.action{ name = "rename-to-x", title = "Rename Session To X",
  run = function(a) hearth.api.session_rename{ session = "s1", name = "renamed-by-lua" } end }
hearth.action{ name = "needs-arg", title = "Needs An Argument",
  args = { { name = "n", type = "integer", required = true } },
  run = function(a) hearth.api.session_rename{ session = "s1", name = "n-" .. a.n } end }
"#;

/// Scrolling and selecting in one app must not show in another.
#[test]
fn gui_p06_two_apps_scroll_and_select_on_their_own() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"name": "shared", "command": ["sh", "-c", "seq 1 300; echo E''ND; exec sleep 600"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    wait_server_text(&c, &b, "END");
    // One after the other, to know which client is which.
    let mut ids = vec![];
    let mut second = None;
    for probe in ["probe.json", "probe2.json"] {
        if ids.is_empty() {
            e.start_app(&["--remote-control", "--session", "shared"]);
        } else {
            let mut cmd = Command::new(bin("hearth-app"));
            cmd.args(["--remote-control", "--session", "shared"]).envs(e.envs()).env("HEARTH_APP_PROBE", e.dir.join(probe));
            second = Some(KillOnDrop(cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()));
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let id = loop {
            let list = call(&c, "client.list", json!({}));
            let new = list.as_array().unwrap().iter().find(|x| x["kind"] == "app" && x["remote_control"] == true && !ids.contains(&x["id"]));
            if let Some(x) = new {
                break x["id"].clone();
            }
            assert!(Instant::now() < deadline, "app {} did not connect", ids.len() + 1);
            std::thread::sleep(Duration::from_millis(50));
        };
        ids.push(id);
    }
    let act = |i: usize, action: &str, args: Value| {
        let r = call(&c, "client.action", json!({"action": action, "args": args, "client": ids[i]}));
        assert_eq!(r["delivered"], 1);
    };
    let nonce = std::cell::Cell::new(1000);
    let pane = |i: usize| -> Value {
        nonce.set(nonce.get() + 1);
        act(i, "probe", json!({"nonce": nonce.get()}));
        let path = e.dir.join(["probe.json", "probe2.json"][i]);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = std::fs::read(&path).ok().and_then(|x| serde_json::from_slice::<Value>(&x).ok()).unwrap_or_default();
            if v["nonce"] == nonce.get() {
                return v["panes"][&b].clone();
            }
            assert!(Instant::now() < deadline, "no probe answer from app {i}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let until = |i: usize, what: &str, f: &dyn Fn(&Value) -> bool| -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = pane(i);
            if f(&v) {
                return v;
            }
            assert!(Instant::now() < deadline, "app {i}: {what}: {v}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let bottom = |v: &Value| v["scroll"].as_f64().unwrap_or(0.0) > 100.0 && v["text"].as_str().unwrap_or("").contains("END");
    let start: Vec<Value> = (0..2).map(|i| until(i, "shows the end of the output", &bottom)).collect();
    // Scroll the first app only.
    act(0, "test-scroll", json!({"by": -100}));
    until(0, "scrolled up", &|v| v["scroll"].as_f64().unwrap() < start[0]["scroll"].as_f64().unwrap() - 50.0);
    assert_eq!(pane(1)["scroll"], start[1]["scroll"], "the other app moved");
    // Select in the second app only.
    act(1, "select-all", json!({}));
    until(1, "selected", &|v| v["selected"] == true);
    let first = pane(0);
    assert_eq!(first["selected"], false, "the other app shows the selection");
    assert!(first["scroll"].as_f64().unwrap() < start[0]["scroll"].as_f64().unwrap() - 50.0, "the other app jumped back");
    drop(second);
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        kill(&mut self.0);
    }
}

#[test]
fn gui_p14_the_argument_form_asks_and_runs_the_action() {
    let mut e = Env::new(Some(
        r#"
        hearth.action{ name="dev", title="Start dev server", args={{name="port", type="string", required=true}, {name="count", type="integer"}},
          run=function(a) hearth.call("session.rename", {session="s1", name=a.port .. "/" .. type(a.count) .. "/" .. tostring(a.count)}) end }
    "#,
    ));
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "first session", |p| p["session"].as_str().map(String::from));
    let before = first_session(&c)["name"].clone();
    // Cancelled: nothing runs.
    e.act(&c, "test-palette", json!({"query": "start dev server"}));
    e.wait(&c, "form open", |p| (p["dialog"] == true).then_some(()));
    e.act(&c, "test-form", json!({"values": {"port": "1"}, "button": "Cancel"}));
    e.wait(&c, "form closed", |p| (p["dialog"] == false).then_some(()));
    assert_eq!(first_session(&c)["name"], before);
    // Filled in: the action gets the values with their declared types.
    e.act(&c, "test-palette", json!({"query": "start dev server"}));
    e.wait(&c, "form open", |p| (p["dialog"] == true).then_some(()));
    e.act(&c, "test-form", json!({"values": {"port": "8080", "count": "3"}, "button": "Run"}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while first_session(&c)["name"] != "8080/number/3" {
        assert!(Instant::now() < deadline, "the action did not run: {}", first_session(&c)["name"]);
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn gui_p04_new_terminals_open_where_the_shell_is_now() {
    let mut e = Env::new(Some("hearth.set{ history = 20000 }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let deep = e.dir.join("home/deep");
    std::fs::create_dir(&deep).unwrap();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    // A plain shell does not report the change.
    send(&c, &b, "cd ~/deep; echo in-$PWD");
    wait_server_text(&c, &b, "in-/");
    for (action, n) in [("split-right", 2), ("new-tab", 3)] {
        e.act(&c, action, json!({}));
        let panes = e.wait(&c, action, |p| p["panes"].as_object().filter(|o| o.len() == n).cloned());
        for id in panes.keys() {
            // A new one goes there just before its shell starts.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let info = call(&c, "block.info", json!({"block": id}));
                if info["cwd"]["process"].as_str() == deep.to_str() {
                    break;
                }
                assert!(Instant::now() < deadline, "{action}: {id} is not in {}: {info}\n{}", deep.display(), e.app_log());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    // The app keeps as much scrollback as the server.
    let p = e.probe(&c);
    assert!(p["panes"].as_object().unwrap().values().all(|v| v["scrollback"] == 20000), "{}", p["panes"]);
    // Less history is for new terminals.
    std::fs::write(e.dir.join("cfg/config.lua"), "hearth.set{ history = 500 } hearth.host{ name = 'x', address = 'ssh:x' }").unwrap();
    e.act(&c, "reload-config", json!({}));
    e.wait(&c, "the new config", |p| (p["hosts"].as_array()?.len() == 1).then_some(()));
    e.act(&c, "new-tab", json!({}));
    let p = e.wait(&c, "a new one", |p| p["panes"].as_object()?.values().any(|v| v["scrollback"] == 500).then(|| p.clone()));
    assert_eq!(p["panes"][&b]["scrollback"], 20000);
}

/// Nothing tells the app when a program in a shell ends.
#[test]
fn gui_a_tab_is_named_after_its_shell() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["bash", "--norc", "--noprofile"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let title = |p: &Value| p["tabs"][0]["title"].clone();
    e.wait(&c, "bash", |p| (title(p) == "bash").then_some(()));
    send(&c, &b, "sleep 60");
    let deadline = Instant::now() + Duration::from_secs(10);
    while call(&c, "block.info", json!({"block": b}))["process"]["name"] != "sleep" {
        assert!(Instant::now() < deadline, "sleep never ran");
        std::thread::sleep(Duration::from_millis(20));
    }
    e.act(&c, "split-right", json!({}));
    e.wait(&c, "a split", |p| p["panes"].as_object()?.iter().any(|(id, v)| *id != b && v["focused"] == true && v["sub"].is_u64()).then_some(()));
    e.act(&c, "focus-left", json!({}));
    e.wait(&c, "the first pane", |p| (p["panes"][&b]["focused"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    let p = e.probe(&c);
    assert_eq!((title(&p), p["panes"][&b]["title"].clone()), (json!("bash"), json!("bash")));
}

/// Less `history` is for new terminals: one that is open keeps its own, also
/// when a window shows it anew.
#[test]
fn gui_a_terminal_keeps_the_history_it_was_started_with() {
    let mut e = Env::new(Some("hearth.set{ history = 5000 }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 3000; exec cat"]}))["block"].as_str().unwrap().to_string();
    wait_server_text(&c, &b, "3000");
    std::fs::write(e.dir.join("cfg/config.lua"), "hearth.set{ history = 100 }").unwrap();
    call(&c, "config.reload", json!({}));
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "all of it", |p| (p["panes"][&b]["scrollback"] == 5000 && p["panes"][&b]["scroll"].as_f64()? > 2900.0).then_some(()));
}

/// What a key of the config types is seen, as what is typed by hand.
#[test]
fn gui_a_key_that_sends_text_goes_to_the_end() {
    let mut e = Env::new(Some("hearth.bind('ctrl+shift+k', 'send-text', { args = { text = 'one' } })\nhearth.bind('ctrl+shift+j', 'send-keys', { args = { keys = { 'x' } } })"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 300; exec cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let end = e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then(|| p["panes"][&b]["scroll"].as_f64()).flatten().filter(|s| *s > 100.0));
    for key in ['K', 'J'] {
        screen.key(0xff55, SHIFT);
        e.wait(&c, "scrolled up", |p| (p["panes"][&b]["scroll"].as_f64()? < end).then_some(()));
        screen.key(key as u32, CTRL | SHIFT);
        e.wait(&c, "at the end", |p| (p["panes"][&b]["scroll"].as_f64()? >= end).then_some(()));
    }
}

/// The arrows of the keypad, with Num Lock off, are arrows.
#[test]
fn gui_the_keys_of_the_keypad_count_as_the_others() {
    let mut e = Env::new(Some("hearth.mode{ name = 'm', exclusive = true, bindings = { left = 'new-tab' } }\nhearth.bind('ctrl+shift+m', 'enter-mode', { args = { mode = 'm' } })"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": ["cat", "-v"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let (left, right, home) = (0xff96, 0xff98, 0xff95);
    screen.key(left, ALT);
    e.wait(&c, "the left pane", |p| (p["panes"][&a]["focused"] == true).then_some(()));
    screen.key(right, ALT);
    e.wait(&c, "the right pane", |p| (p["panes"][&b]["focused"] == true).then_some(()));
    // In a mode that keeps all others.
    screen.key('M' as u32, CTRL | SHIFT);
    screen.key(home, 0);
    screen.key(left, 0);
    e.wait(&c, "a new tab", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    assert!(!server_text(&c, &b).contains("^["), "{}", server_text(&c, &b));
}

#[test]
fn gui_find_searches_the_whole_scrollback() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let script = "seq 1 50; echo 'Needle (one)'; seq 1 200; echo 'needle (two)'; seq 1 200; echo E''ND; exec sleep 600";
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", script]}));
    let b = ids["block"].as_str().unwrap().to_string();
    wait_server_text(&c, &b, "END");
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "at the end", |p| pane_text(p, &b).contains("END").then_some(()));
    let selection = |p: &Value| p["panes"][&b]["selection"].as_str().map(|s| s.trim_end().to_string());
    // The key opens the bar; text is searched as typed, not as a pattern.
    e.act(&c, "test-key", json!({"keys": "ctrl+shift+f"}));
    e.wait(&c, "bar open and focused", |p| (p["find"]["open"] == true && p["find"]["focused"] == true).then_some(()));
    // Selected and scrolled to: the newer one is on line 252, the older on 51.
    let shown = |p: &Value, text: &str, lines: std::ops::Range<f64>| (selection(p)? == text && lines.contains(&p["panes"][&b]["scroll"].as_f64()?)).then_some(());
    e.act(&c, "test-find", json!({"type": "need"}));
    e.wait(&c, "newest match", |p| shown(p, "need", 200.0..252.0));
    // Typing on stays at that match.
    e.act(&c, "test-find", json!({"type": "le ("}));
    e.wait(&c, "the same match", |p| shown(p, "needle (", 200.0..252.0));
    // Enter goes on to the older one, Shift+Enter comes back.
    e.act(&c, "test-find", json!({}));
    e.wait(&c, "older match", |p| shown(p, "Needle (", 0.0..51.0));
    e.act(&c, "test-find", json!({"signal": "next-match"}));
    e.wait(&c, "newer match", |p| (selection(p)? == "needle (").then_some(()));
    // A capital makes case count; a text that is not there says so.
    e.act(&c, "find", json!({"text": "Needle"}));
    e.wait(&c, "exact case", |p| (selection(p)? == "Needle").then_some(()));
    // The only match stays found.
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(200));
        e.act(&c, "test-find", json!({}));
        let p = e.probe(&c);
        assert_eq!((selection(&p).as_deref(), &p["find"]["missing"]), (Some("Needle"), &json!(false)));
    }
    e.act(&c, "find", json!({"text": "NEEDLE"}));
    e.wait(&c, "no match", |p| (p["find"]["missing"] == true).then_some(()));
    // Escape closes it and typing goes to the terminal again.
    e.act(&c, "test-find", json!({"signal": "stop-search"}));
    e.wait(&c, "bar closed", |p| (p["find"]["open"] == false && p["panes"][&b]["focused"] == true).then_some(()));
}

#[test]
fn gui_programs_are_told_the_colors_of_the_app() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    send(&c, &b, r"printf '\033]11;?\033\\'; IFS= read -rs -d '\' x; echo bg-${x#*rgb:}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !["bg-ffff/ffff/ffff", "bg-1e1e/1e1e/1e1e"].iter().any(|x| server_text(&c, &b).contains(x)) {
        assert!(Instant::now() < deadline, "{}", server_text(&c, &b));
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The built-in actions that no other test uses, each by its effect.
#[test]
fn gui_every_other_action_does_what_it_says() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let first = e.wait(&c, "first pane", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    let layout = || first_session(&c)["windows"][0]["layout"].clone();
    let until = |what: &str, ok: &dyn Fn(&Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ok(&first_session(&c)) {
            assert!(Instant::now() < deadline, "{what}: {}", first_session(&c));
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    // New panes go where they should: up on top of left, right of `first`.
    e.act(&c, "split-left", json!({}));
    let left = e.wait(&c, "left pane", |p| p["focused"].as_str().filter(|b| *b != first).map(String::from));
    e.act(&c, "split-up", json!({}));
    let top = e.wait(&c, "top pane", |p| p["focused"].as_str().filter(|b| *b != first && *b != left).map(String::from));
    let l = layout();
    assert_eq!([&l["axis"], &l["b"]["block"], &l["a"]["axis"], &l["a"]["a"]["block"], &l["a"]["b"]["block"]], ["horizontal", first.as_str(), "vertical", top.as_str(), left.as_str()]);
    e.wait(&c, "all laid out", |p| p["panes"].as_object()?.values().all(|x| x["mapped"] == true && x["sub"].is_u64()).then_some(()));
    // `right` from either left pane is `first`; `left` from there goes back.
    e.act(&c, "focus-down", json!({}));
    e.wait(&c, "down", |p| (p["focused"] == left.as_str()).then_some(()));
    e.act(&c, "focus-up", json!({}));
    e.wait(&c, "up", |p| (p["focused"] == top.as_str()).then_some(()));
    e.act(&c, "focus-right", json!({}));
    e.wait(&c, "right", |p| (p["focused"] == first.as_str()).then_some(()));
    e.act(&c, "focus-left", json!({}));
    e.wait(&c, "left", |p| (p["focused"] != first.as_str()).then_some(()));
    let ratio = |s: &Value, path: &str| s["windows"][0]["layout"].pointer(path).and_then(Value::as_f64).unwrap();
    e.act(&c, "grow-right", json!({}));
    until("grow right", &|s| ratio(s, "/ratio") > 0.52);
    e.act(&c, "grow-down", json!({}));
    until("grow down", &|s| ratio(s, "/a/ratio") > 0.52);
    e.act(&c, "grow-up", json!({}));
    until("grow up", &|s| ratio(s, "/a/ratio") < 0.52);
    e.act(&c, "balance", json!({}));
    // The same area for each of the three.
    until("balance", &|s| (ratio(s, "/ratio") - 2.0 / 3.0).abs() < 0.01);

    // Another viewer has the size of `first`; the app takes it back.
    e.act(&c, "focus-right", json!({}));
    e.wait(&c, "on the first pane", |p| (p["focused"] == first.as_str()).then_some(()));
    let sub = call(&c, "terminal.attach", json!({"block": first, "cols": 33, "rows": 11}))["sub"].clone();
    call(&c, "block.own", json!({"block": first, "mode": "take"}));
    e.wait(&c, "other size", |p| (p["panes"][&first]["pty"] == json!([33, 11])).then_some(()));
    e.act(&c, "take-size", json!({}));
    e.wait(&c, "own size again", |p| (p["panes"][&first]["pty"] == json!([p["panes"][&first]["cols"], p["panes"][&first]["rows"]]) && p["panes"][&first]["pty"][0] != 33).then_some(()));
    call(&c, "terminal.detach", json!({"sub": sub}));

    // Copy what is selected, paste it back.
    send(&c, &first, "clear; echo copied-$((40+2))");
    wait_server_text(&c, &first, "copied-42");
    e.act(&c, "find", json!({"text": "copied-42"}));
    e.wait(&c, "selected", |p| (p["panes"][&first]["selection"] == "copied-42").then_some(()));
    e.act(&c, "copy", json!({}));
    e.act(&c, "test-clipboard", json!({}));
    e.wait(&c, "in the clipboard", |p| p["log"].as_array()?.iter().any(|l| l == "clipboard=copied-42").then_some(()));
    // In the find bar, paste is for the bar.
    e.act(&c, "test-find", json!({"signal": "stop-search"}));
    e.wait(&c, "bar closed", |p| (p["find"]["open"] == false && p["panes"][&first]["focused"] == true).then_some(()));
    call(&c, "terminal.send_text", json!({"block": first, "text": "echo again-"}));
    e.act(&c, "paste", json!({}));
    // A long prompt wraps it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !server_text(&c, &first).replace('\n', "").contains("again-copied-42") {
        assert!(Instant::now() < deadline, "not pasted: {}", server_text(&c, &first));
        std::thread::sleep(Duration::from_millis(50));
    }

    for (action, ok) in [("font-bigger", 1.1), ("font-reset", 1.0), ("font-smaller", 1.0 / 1.1)] {
        e.act(&c, action, json!({}));
        e.wait(&c, action, |p| ((p["panes"][&first]["font_scale"].as_f64()? - ok).abs() < 0.001).then_some(()));
    }

    // Closing asks when a program runs, not at a prompt.
    for busy in [true, false] {
        e.act(&c, "split-right", json!({}));
        let b = e.wait(&c, "a pane to close", |p| p["focused"].as_str().filter(|b| ![&first, &left, &top].iter().any(|x| x == b) && p["panes"][*b]["sub"].is_u64()).map(String::from));
        wait_server_text(&c, &b, "$");
        if busy {
            send(&c, &b, "echo now; sleep 60");
            let deadline = Instant::now() + Duration::from_secs(5);
            while call(&c, "block.info", json!({"block": b}))["process"]["name"] != "sleep" {
                assert!(Instant::now() < deadline, "sleep did not start");
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        e.act(&c, "close-pane", json!({}));
        if busy {
            e.wait(&c, "a question", |p| (p["dialog"] == true).then_some(()));
            assert_eq!(call(&c, "block.info", json!({"block": b}))["exit"], Value::Null);
            e.act(&c, "test-form", json!({"values": {}, "button": "Close Pane"}));
        }
        e.wait(&c, "it closed", |p| (p["dialog"] == false && p["panes"][&b].is_null()).then_some(()));
    }

    // Names, given and through the dialog.
    e.act(&c, "rename-tab", json!({"name": "logs"}));
    e.act(&c, "rename-session", json!({"name": "ops"}));
    until("names", &|s| s["name"] == "ops" && s["windows"][0]["name"] == "logs");
    e.act(&c, "rename-tab", json!({}));
    e.wait(&c, "dialog", |p| (p["dialog"] == true).then_some(()));
    e.act(&c, "test-close-dialog", json!({}));
    e.wait(&c, "no dialog", |p| (p["dialog"] == false).then_some(()));

    e.act(&c, "new-tab", json!({}));
    e.wait(&c, "second tab", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    e.act(&c, "prev-tab", json!({}));
    e.wait(&c, "previous tab", |p| (p["tabs"][0]["selected"] == true).then_some(()));
    e.act(&c, "next-tab", json!({}));
    e.wait(&c, "next tab", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    e.wait(&c, "its pane", |p| (p["focused"].is_string() && p["focused"] != first.as_str()).then_some(()));
    e.act(&c, "close-tab", json!({}));
    e.wait(&c, "a question", |p| (p["dialog"] == true).then_some(()));
    e.act(&c, "test-form", json!({"values": {}, "button": "Close Tab"}));
    e.wait(&c, "one tab", |p| (p["tabs"].as_array()?.len() == 1).then_some(()));

    e.act(&c, "new-session", json!({}));
    let second = e.wait(&c, "another session", |p| p["session"].as_str().filter(|s| *s != "s1").map(String::from));
    e.act(&c, "switch-session", json!({}));
    let items = e.wait(&c, "session list", |p| p["palette"].as_array().filter(|a| !a.is_empty()).cloned());
    assert!(items.iter().any(|i| i.as_str().unwrap().contains("ops")), "{items:?}");
    e.act(&c, "test-close-dialog", json!({}));
    e.act(&c, "switch-session-to", json!({"session": "ops"}));
    e.wait(&c, "back in the first session", |p| (p["session"] == "s1").then_some(()));
    assert_ne!(second, "s1");

    std::fs::write(e.dir.join("cfg/config.lua"), "hearth.bind('ctrl+shift+y', 'new-tab')").unwrap();
    e.act(&c, "reload-config", json!({}));
    e.wait(&c, "new key", |p| {
        call(&c, "config.get", json!({}))["bindings"].as_array().filter(|b| b.len() == 1)?;
        p["config_loaded"].as_bool().filter(|b| *b).map(|_| ())
    });
    // Off: the window no longer takes orders.
    e.act(&c, "toggle-remote-control", json!({}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while c.call("client.action", json!({"action": "new-tab", "args": {}})).is_ok_and(|r| r["delivered"] != 0) {
        assert!(Instant::now() < deadline, "still controlled");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn gui_font_and_colors_come_from_the_config() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    let ask = |n: &str, want: &str| {
        // Asked again until then: the app tells the server on a connection of
        // its own, maybe just after the question.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            send(&c, &b, &format!(r"clear; printf '\033]{n};?\033\\'; IFS= read -rs -d '\' x; echo is-${{x#*rgb:}}"));
            if c.call("terminal.wait_text", json!({"block": b, "text": want, "timeout_ms": 1000})).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "OSC {n}: not {want}: {}", server_text(&c, &b));
        }
    };
    // Unset: what VTE itself draws.
    ask("4;1", "is-c0c0/0000/0000");
    ask("4;9", "is-ffff/3f3f/3f3f");
    let palette: Vec<String> = (0..16).map(|i| format!("'#0102{i:02x}'")).collect();
    let cfg = format!("hearth.set{{ font = 'Monospace 17', foreground = '#aabbcc', background = '#102030', palette = {{ {} }} }}", palette.join(", "));
    std::fs::write(e.dir.join("cfg/config.lua"), cfg).unwrap();
    assert_eq!(call(&c, "config.reload", json!({}))["diagnostics"], json!([]));
    e.wait(&c, "the new font", |p| (p["panes"][&b]["font"] == "Monospace 17").then_some(()));
    ask("4;9", "is-0101/0202/0909");
    ask("11", "is-1010/2020/3030");
    // A mistake is reported, and the rest still counts.
    std::fs::write(e.dir.join("cfg/config.lua"), "hearth.set{ font = 'Monospace 9', background = 'blue', palette = { '#000000' } }").unwrap();
    assert_eq!(call(&c, "config.reload", json!({}))["diagnostics"].as_array().unwrap().len(), 2);
    e.wait(&c, "the font", |p| (p["panes"][&b]["font"] == "Monospace 9").then_some(()));
}

#[test]
fn gui_sessions_are_in_order_and_ended_terminals_say_how() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let mut made = vec![];
    for i in 0..5 {
        // Names are text, not markup.
        let v = call(&c, "session.create", json!({"name": format!("a & <b> {i}"), "command": ["sh", "-c", "exit 3"]}));
        made.push(v["session"].clone());
        call(&c, "terminal.wait", json!({"block": v["block"]}));
    }
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let p = e.wait(&c, "attached", |p| p["panes"].as_object()?.values().any(|v| v["sub"].is_u64()).then(|| p.clone()));
    assert_eq!(p["sessions"], json!(made));
    assert_eq!(p["session"], made[0]);
    let note = p["panes"].as_object().unwrap().values().next().unwrap()["note"].clone();
    assert_eq!(note, "exited with code 3");
    assert_eq!(p["tabs"][0]["title"], "sh", "{}", p["tabs"]);
    e.act(&c, "test-session-menu", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    e.probe(&c);
    assert!(!e.app_log().contains("markup"), "{}", e.app_log());
}

#[test]
fn gui_p04_new_window_opens_with_a_new_session() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "first session", |p| p["session"].as_str().map(String::from));
    assert_eq!(call(&c, "session.list", json!({})).as_array().unwrap().len(), 1);
    assert_eq!(e.act(&c, "new-window", json!({})), 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let sessions = call(&c, "session.list", json!({})).as_array().unwrap().len();
        let apps = call(&c, "client.list", json!({})).as_array().unwrap().iter().filter(|x| x["kind"] == "app").count();
        if sessions == 2 && apps == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "new window: {sessions} session(s), {apps} app client(s); log:\n{}", e.app_log());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!e.app_log().contains("not connected"), "{}", e.app_log());
}

#[test]
fn gui_p14_moving_in_the_palette_keeps_typing_in_the_search_box() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "first session", |p| p["session"].as_str().map(String::from));
    e.act(&c, "command-palette", json!({}));
    e.wait(&c, "palette open", |p| (p["palette_state"]["search_focused"] == true).then_some(()));
    e.act(&c, "test-palette-move", json!({"by": 1}));
    e.act(&c, "test-palette-move", json!({"by": 1}));
    let st = e.wait(&c, "moved", |p| (p["palette_state"]["selected"] == 2).then(|| p["palette_state"].clone()));
    assert_eq!(st["search_focused"], true, "moving the selection took focus from the search box");
    e.act(&c, "test-close-dialog", json!({}));
}

#[test]
fn gui_p16_osc_9_and_777_notify_for_a_hidden_pane() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({}));
    let b = ids["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    e.act(&c, "new-tab", json!({}));
    e.wait(&c, "second tab selected", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    // The desktop shows the newest one of a terminal.
    for (says, shown) in [("9;build finished", "| build finished"), ("777;notify;CI;all green", ": CI | all green")] {
        send(&c, &b, &format!("printf '\\033]{says}\\007'"));
        e.wait(&c, shown, |p| p["notified"].as_array()?.iter().any(|n| n.as_str().unwrap().ends_with(shown)).then_some(()));
    }
}

#[test]
fn gui_p08_host_list_comes_only_from_this_computers_server() {
    let mut e = Env::new(Some("hearth.host{ name = \"box\", address = \"ssh:me@box\" }\n"));
    e.start_daemon();
    let mut other = Env::new(Some("hearth.host{ name = \"evil\", address = \"cmd:touch /tmp/x\" }\n"));
    other.start_daemon();
    let (c, _rx) = other.client();
    // On another host: its list must not be offered, this computer's is.
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", other.sock().display(), bin("hearth").display());
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    let loaded = |p: &Value| (p["config_loaded"] == true && p["hosts"].as_array().is_some_and(|h| !h.is_empty())).then(|| p["hosts"].clone());
    let hosts = e.wait(&c, "config and hosts loaded", loaded);
    assert_eq!(hosts, json!([["ssh:me@box", "box"]]), "only this computer's hosts");
    // Loading the other server's config again changes nothing.
    e.act(&c, "reload-config", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(e.wait(&c, "loaded again", loaded), json!([["ssh:me@box", "box"]]));
    kill(e.app.as_mut().unwrap());
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    assert_eq!(e.wait(&c, "hosts loaded", loaded), json!([["ssh:me@box", "box"]]));
}

#[test]
fn gui_p08_a_remote_server_does_not_decide_what_keys_do_here() {
    // This computer binds one key, the other host another.
    let mut e = Env::new(Some("hearth.bind('ctrl+shift+u', 'new-tab')\nhearth.set{ font = 'Monospace 15' }\n"));
    e.start_daemon();
    let mut other = Env::new(Some("hearth.bind('ctrl+shift+y', 'new-tab')\nhearth.set{ font = 'Monospace 21' }\n"));
    other.start_daemon();
    let (c, _rx) = other.client();
    call(&c, "session.create", json!({}));
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", other.sock().display(), bin("hearth").display());
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    e.wait(&c, "config loaded", |p| (p["config_loaded"] == true && p["tabs"].as_array()?.len() == 1).then_some(()));
    // Had the first key made a tab, there would be three.
    e.act(&c, "test-key", json!({"keys": "ctrl+shift+y"}));
    e.act(&c, "test-key", json!({"keys": "ctrl+shift+t"}));
    e.wait(&c, "tab from the default key", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    e.wait(&c, "still two tabs", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    // This computer's own key works, also in a window opened on another host.
    e.act(&c, "test-key", json!({"keys": "ctrl+shift+u"}));
    e.wait(&c, "tab from this computer's key", |p| (p["tabs"].as_array()?.len() == 3).then_some(()));
    e.wait(&c, "this computer's font", |p| p["panes"].as_object()?.values().all(|v| v["font"] == "Monospace 15").then_some(()));
}

/// A server is asked not to send actions to a window that is not remote
/// controlled. Another host's may do it anyway.
#[test]
fn gui_p08_a_server_cannot_drive_a_window_that_did_not_allow_it() {
    use hearth_core::proto::{self, Frame};
    for allowed in [true, false] {
        let mut e = Env::new(None);
        let listener = std::os::unix::net::UnixListener::bind(e.sock()).unwrap();
        e.start_app(if allowed { &["--remote-control"] } else { &[] });
        let (mut s, _) = listener.accept().unwrap();
        proto::read_frame(&mut s).unwrap();
        let mut send = |v: Value| proto::write_frame(&mut s, &Frame::Json(v)).unwrap();
        send(json!({"type": "welcome", "protocol": proto::PROTOCOL, "version": proto::PROTOCOL_VERSION, "client_id": "c1", "server": {"incarnation": "x"}}));
        send(json!({"type": "event", "event": "client.action", "data": {"action": "reload-config", "args": {}}}));
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut asked = vec![];
        while let Ok(Some(Frame::Json(v))) = proto::read_frame(&mut s) {
            asked.push(v["method"].as_str().unwrap_or("").to_string());
        }
        assert!(asked.iter().any(|m| m == "config.get"), "{asked:?}");
        assert_eq!(asked.iter().any(|m| m == "config.reload"), allowed, "{asked:?}");
    }
}

/// More output than the app shows in time: it must skip ahead, not queue it all,
/// and end up with what the server has.
#[test]
fn gui_p03_a_flood_ends_with_the_right_screen() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    send(&c, &b, "yes 0123456789012345678901234567890123456789 | head -c 40000000; echo flood-$((40+2))");
    call(&c, "terminal.wait_text", json!({"block": b, "text": "flood-42", "timeout_ms": 60000}));
    e.wait(&c, "the end of it", |p| p["panes"][&b]["text"].as_str()?.contains("flood-42").then_some(()));
    send(&c, &b, "clear; echo still-$((40+2))");
    e.wait(&c, "goes on", |p| (p["panes"][&b]["text"].as_str()?.contains("still-42") && p["panes"][&b]["sub"].is_u64()).then_some(()));
}

/// The same in the full-screen view: nothing of it stays on the shell's screen.
#[test]
fn gui_p03_a_flood_in_the_full_screen_view_leaves_nothing_behind() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    send(&c, &b, "clear; echo before; printf '\\033[?1049h'; yes flood-$((40+1)) | head -c 30000000; echo all-$((40+3)); sleep 2; printf '\\033[?1049l'; echo after-$((40+2))");
    call(&c, "terminal.wait_text", json!({"block": b, "text": "flood-41", "timeout_ms": 10000}));
    // Too busy for a moment, so that it is cut off.
    let app = e.app.as_ref().unwrap().id().to_string();
    let signal = |s: &str| assert!(Command::new("kill").args([s, &app]).status().unwrap().success());
    signal("-STOP");
    call(&c, "terminal.wait_text", json!({"block": b, "text": "all-43", "timeout_ms": 60000}));
    signal("-CONT");
    call(&c, "terminal.wait_text", json!({"block": b, "text": "after-42", "timeout_ms": 60000}));
    let text = e.wait(&c, "the end of it", |p| p["panes"][&b]["text"].as_str().filter(|t| t.contains("after-42")).map(String::from));
    assert_eq!(e.probe(&c)["panes"][&b]["fed"][0], 2, "snapshots");
    assert!(text.starts_with("before\nafter-42\n"), "{text}");
}

/// A slow link: the viewer is cut off for falling behind and the answer to
/// its new attach takes a while. Ctrl-C typed meanwhile must arrive.
#[test]
fn gui_p03_keys_typed_while_a_pane_attaches_again_arrive() {
    use hearth_core::proto::{self, Frame};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{Arc, Mutex};
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    // Between app and server: passes everything on, but can keep the answers
    // to attach requests back.
    #[derive(Default)]
    struct Relay {
        hold: bool,
        attaches: Vec<Value>,
        detached: Vec<Value>,
        kept: Vec<Frame>,
    }
    let link = e.dir.join("link.sock");
    let listener = UnixListener::bind(&link).unwrap();
    let relay = Arc::new(Mutex::new(Relay::default()));
    e.start_app(&["--remote-control", "--host", &format!("unix:{}", link.display())]);
    let (mut app, _) = listener.accept().unwrap();
    let mut server = UnixStream::connect(e.sock()).unwrap();
    let to_app = Arc::new(Mutex::new(app.try_clone().unwrap()));
    let mut to_server = server.try_clone().unwrap();
    let r = relay.clone();
    std::thread::spawn(move || {
        while let Ok(Some(f)) = proto::read_frame(&mut app) {
            if let Frame::Json(v) = &f {
                match v["method"].as_str() {
                    Some("terminal.attach") => r.lock().unwrap().attaches.push(v["id"].clone()),
                    Some("terminal.detach") => r.lock().unwrap().detached.push(v["params"]["sub"].clone()),
                    _ => {}
                }
            }
            proto::write_frame(&mut to_server, &f).unwrap();
        }
    });
    let (r, out) = (relay.clone(), to_app.clone());
    std::thread::spawn(move || {
        while let Ok(Some(f)) = proto::read_frame(&mut server) {
            let mut r = r.lock().unwrap();
            if r.hold && matches!(&f, Frame::Json(v) if v["type"] == "response" && r.attaches.contains(&v["id"])) {
                r.kept.push(f);
                continue;
            }
            drop(r);
            let _ = proto::write_frame(&mut *out.lock().unwrap(), &f);
        }
    });
    e.wait_app(&c);
    let sub = e.wait(&c, "attached", |p| p["panes"][&b]["sub"].as_u64());
    relay.lock().unwrap().hold = true;
    let lost = json!({"type": "event", "event": "terminal.lost", "data": {"sub": sub, "reason": "slow"}});
    proto::write_frame(&mut *to_app.lock().unwrap(), &Frame::Json(lost)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while relay.lock().unwrap().kept.is_empty() {
        assert!(Instant::now() < deadline, "did not attach again");
        std::thread::sleep(Duration::from_millis(20));
    }
    e.act(&c, "test-type", json!({"text": "in-between\r"}));
    wait_server_text(&c, &b, "in-between");
    let kept = {
        let mut r = relay.lock().unwrap();
        r.hold = false;
        std::mem::take(&mut r.kept)
    };
    for f in kept {
        proto::write_frame(&mut *to_app.lock().unwrap(), &f).unwrap();
    }
    e.wait(&c, "attached again", |p| p["panes"][&b]["sub"].as_u64().filter(|s| *s != sub));
    e.act(&c, "test-type", json!({"text": "after\r"}));
    wait_server_text(&c, &b, "after");
    // Echoed by the terminal and repeated by cat: typed once, in order.
    assert_eq!(server_text(&c, &b).split_whitespace().collect::<Vec<_>>(), ["in-between", "in-between", "after", "after"]);
    assert_same_screen(&mut e, &c, &b);
    assert_eq!(relay.lock().unwrap().detached, [json!(sub)], "the old subscription is given up");
}

#[test]
fn gui_p05_more_splits_than_fit_do_not_end_the_app() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    for n in 2..=40 {
        // Always the same one, so that it gets half of what it had.
        call(&c, "block.split", json!({"block": b, "direction": if n % 2 == 0 { "down" } else { "right" }}));
        e.wait(&c, "the new pane", |p| (p["panes"].as_object()?.len() == n).then_some(()));
    }
}

/// The name is in the header bar, and a pane is never narrower than that.
#[test]
fn gui_p04_a_very_long_session_name_does_not_stretch_the_window() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    let cols = e.probe(&c)["panes"][&b]["cols"].clone();
    for name in ["n".repeat(300), "Wide Name ".repeat(7000)] {
        call(&c, "session.rename", json!({"session": "s1", "name": name}));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(e.probe(&c)["panes"][&b]["cols"], cols);
    }
}

/// GTK takes no text with a zero byte in it, and all windows are one process.
#[test]
fn gui_p16_a_zero_byte_from_a_program_does_not_end_the_app() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let b = e.wait(&c, "attached", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["sub"].is_u64()).map(|(k, _)| k.clone()));
    // "a\0b" for the clipboard, in a status message, and as a name.
    send(&c, &b, r"printf '\033]52;c;YQBi\007\033]7501;state=blocked:app=x:msg=YQBi\033\\'; echo sent-$((1+1))");
    wait_server_text(&c, &b, "sent-2");
    call(&c, "session.rename", json!({"session": "s1", "name": "a\u{0}b"}));
    e.wait(&c, "still there", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    e.wait(&c, "copied", |p| p["log"].as_array()?.iter().any(|l| l.as_str().is_some_and(|l| l.contains("to the clipboard"))).then_some(()));
    e.act(&c, "test-clipboard", json!({}));
    e.wait(&c, "the clipboard", |p| p["log"].as_array()?.iter().any(|l| l == "clipboard=ab").then_some(()));
}

/// A broken or hostile server: real traffic with values swapped for odd ones.
/// The window may show nonsense, but it shares its process with all others.
#[test]
fn gui_p08_the_app_survives_a_server_that_talks_nonsense() {
    use hearth_core::proto::{self, Frame};
    use std::os::unix::net::{UnixListener, UnixStream};
    /// Seeded xorshift: the same "random" on every run.
    fn next(r: &mut u64) -> usize {
        *r ^= *r << 13;
        *r ^= *r >> 7;
        *r ^= *r << 17;
        (*r >> 33) as usize
    }
    fn spoil(v: &mut Value, r: &mut u64) {
        if next(r) % 12 == 0 {
            let odd = [json!(null), json!(-1), json!(u64::MAX), json!(1e300), json!(""), json!("\u{0}\u{202e}<b>&"), json!([]), json!({}), json!([[[]]]), json!(true), json!("x".repeat(70_000)), json!({"type": "split"})];
            *v = odd[next(r) % odd.len()].clone();
            return;
        }
        match v {
            Value::Array(a) => a.iter_mut().for_each(|x| spoil(x, r)),
            Value::Object(o) => o.iter_mut().for_each(|(k, x)| match k.as_str() {
                "ratio" if next(r) % 3 == 0 => *x = json!([1e300, -1e300, 2.0][next(r) % 3]),
                _ => spoil(x, r),
            }),
            _ => {}
        }
    }
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({}));
    call(&c, "block.split", json!({"block": ids["block"], "direction": "right"}));
    let link = e.dir.join("link.sock");
    let listener = UnixListener::bind(&link).unwrap();
    let sock = e.sock();
    std::thread::spawn(move || {
        let mut r = std::env::var("HEARTH_TEST_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0x2545_f491_4f6c_dd1d);
        for app in listener.incoming() {
            let (mut app, mut server) = (app.unwrap(), UnixStream::connect(&sock).unwrap());
            let (mut from_app, mut to_server) = (app.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_app, &mut to_server);
                let _ = to_server.shutdown(std::net::Shutdown::Both);
            });
            let mut n = 0;
            while let Ok(Some(mut f)) = proto::read_frame(&mut server) {
                n += 1;
                match &mut f {
                    Frame::Json(v) if n > 1 => {
                        for part in ["result", "data"] {
                            spoil(&mut v[part], &mut r);
                        }
                    }
                    Frame::Data { offset, .. } if next(&mut r) % 20 == 0 => *offset = u64::MAX - 5,
                    Frame::Snapshot { bytes, .. } if next(&mut r) % 4 == 0 => bytes.truncate(bytes.len() / 2),
                    _ => {}
                }
                if proto::write_frame(&mut app, &f).is_err() || n == 60 {
                    break;
                }
            }
            // A new connection now and then, to see many beginnings.
            let _ = app.shutdown(std::net::Shutdown::Both);
        }
    });
    e.start_app(&["--remote-control", "--host", &format!("unix:{}", link.display())]);
    let end = Instant::now() + Duration::from_secs(12);
    let mut i = 0;
    while Instant::now() < end {
        i += 1;
        let _ = c.call("session.rename", json!({"session": ids["session"], "name": format!("n{i}")}));
        let _ = c.call("terminal.send_text", json!({"block": ids["block"], "text": "ls\r"}));
        if i % 9 == 0 {
            let _ = c.call("block.split", json!({"block": ids["block"], "direction": "down"}));
        }
        if i % 9 == 5 {
            let _ = c.call("window.create", json!({"session": ids["session"]}));
        }
        let ended = e.app.as_mut().unwrap().try_wait().unwrap();
        assert!(ended.is_none(), "the app ended ({ended:?}) after {i} rounds:\n{}", e.app_log());
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// 0.1.3 does not number the reports: the same one again looks like the last.
#[test]
fn gui_a_report_said_again_by_an_older_server_is_told_again() {
    use hearth_core::proto::{self, Frame};
    use std::os::unix::net::{UnixListener, UnixStream};
    fn unnumbered(v: &mut Value) {
        match v {
            Value::Array(a) => a.iter_mut().for_each(unnumbered),
            Value::Object(o) => {
                if o.contains_key("state") {
                    o.remove("n");
                }
                o.values_mut().for_each(unnumbered);
            }
            _ => {}
        }
    }
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["cat"]}));
    let says = r"while read x; do printf '\033]7501;%s\033\\' $x; done";
    let other = call(&c, "window.create", json!({"session": ids["session"], "command": ["sh", "-c", says]}))["block"].as_str().unwrap().to_string();
    call(&c, "block.focus", json!({"block": ids["block"]}));
    let link = e.dir.join("link.sock");
    let listener = UnixListener::bind(&link).unwrap();
    let sock = e.sock();
    std::thread::spawn(move || {
        for app in listener.incoming() {
            let (mut app, mut server) = (app.unwrap(), UnixStream::connect(&sock).unwrap());
            let (mut from_app, mut to_server) = (app.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut from_app, &mut to_server));
            while let Ok(Some(mut f)) = proto::read_frame(&mut server) {
                if let Frame::Json(v) = &mut f {
                    unnumbered(v);
                }
                if proto::write_frame(&mut app, &f).is_err() {
                    break;
                }
            }
        }
    });
    e.start_app(&["--remote-control", "--host", &format!("unix:{}", link.display())]);
    e.wait_app(&c);
    let here = |b: &Value| {
        let b = b.as_str().unwrap().to_string();
        move |p: &Value| (p["focused"] == b.as_str() && p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then_some(())
    };
    e.wait(&c, "the first tab", here(&ids["block"]));
    for n in 1..=3 {
        call(&c, "terminal.send_text", json!({"block": other, "text": "state=done:app=script\r"}));
        e.wait(&c, &format!("told {n} times"), |p| (p["notified_times"] == n).then_some(()));
        e.act(&c, "next-tab", json!({}));
        e.wait(&c, "seen", here(&json!(other)));
        e.act(&c, "prev-tab", json!({}));
        e.wait(&c, "the first tab", here(&ids["block"]));
    }
    // A question waits while a helper goes on: told once.
    call(&c, "terminal.send_text", json!({"block": other, "text": "id=a:state=blocked:app=a\r"}));
    e.wait(&c, "the question", |p| (p["notified_times"] == 4).then_some(()));
    for n in 1..=5 {
        call(&c, "terminal.send_text", json!({"block": other, "text": format!("id=b:state=working:app=b:progress={n}\r")}));
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(call(&c, "terminal.status", json!({"block": other}))["records"].as_array().unwrap().iter().filter(|r| r["app"] == "b").count(), 1);
    assert_eq!(e.probe(&c)["notified_times"], 4);
}

#[test]
fn gui_p10_an_unreachable_host_is_tried_less_and_less_often() {
    let mut e = Env::new(None);
    let tries = e.dir.join("tries");
    let script = e.dir.join("ssh.sh");
    std::fs::write(&script, format!("echo try >> {}\necho 'box: No route to host' >&2\nexit 255\n", tries.display())).unwrap();
    e.start_app(&["--host", &format!("cmd:sh {}", script.display())]);
    let count = || std::fs::read_to_string(&tries).map_or(0, |t| t.lines().count());
    let deadline = Instant::now() + Duration::from_secs(10);
    while count() == 0 {
        assert!(Instant::now() < deadline, "never tried");
        std::thread::sleep(Duration::from_millis(20));
    }
    // After 0.5, 1.5 and 3.5 s; not every half second.
    std::thread::sleep(Duration::from_secs(5));
    assert!((3..=5).contains(&count()), "{} tries in 5 s", count());
}

#[test]
fn gui_p14_bindings_sequences_modes_palette_and_config_actions() {
    let mut e = Env::new(Some(CONFIG));
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({}));
    assert_eq!(ids["session"], "s1");
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "first pane", |p| (p["panes"].as_object()?.len() == 1).then_some(()));

    // A two-chord sequence: the prefix is shown, then the action runs.
    e.act(&c, "test-key", json!({"keys": "ctrl+a"}));
    e.wait(&c, "pending prefix shown", |p| (p["subtitle"].as_str()?.contains("ctrl+a …")).then_some(()));
    e.act(&c, "test-key", json!({"keys": "c"}));
    e.wait(&c, "new tab from the sequence", |p| (p["tabs"].as_array()?.len() == 2 && p["keys"].is_null()).then_some(()));

    // An exclusive mode: its keys work, it stays on, escape leaves.
    let before = first_session(&c)["windows"][1]["layout"].clone();
    assert_eq!(before["type"], "leaf");
    e.act(&c, "split-right", json!({}));
    e.wait(&c, "split", |p| (p["panes"].as_object()?.len() == 3).then_some(()));
    let r0 = first_session(&c)["windows"][1]["layout"]["ratio"].as_f64().unwrap();
    e.act(&c, "test-key", json!({"keys": "ctrl+a r"}));
    e.wait(&c, "mode on", |p| (p["mode"] == "resize" && p["subtitle"].as_str()?.contains("mode: resize")).then_some(()));
    e.act(&c, "test-key", json!({"keys": "h h"}));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = first_session(&c)["windows"][1]["layout"]["ratio"].as_f64().unwrap();
        if r < r0 - 0.05 {
            break;
        }
        assert!(Instant::now() < deadline, "grow-left did not move the divider ({r0} -> {r})");
        std::thread::sleep(Duration::from_millis(50));
    }
    let p = e.probe(&c);
    assert_eq!(p["mode"], "resize", "mode stays on after an action");
    e.act(&c, "test-key", json!({"keys": "escape"}));
    e.wait(&c, "mode off", |p| p["mode"].is_null().then_some(()));

    // A config action bound to a chord.
    e.act(&c, "test-key", json!({"keys": "ctrl+shift+r"}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while first_session(&c)["name"] != "renamed-by-lua" {
        assert!(Instant::now() < deadline, "config action did not run: {}", e.app_log());
        std::thread::sleep(Duration::from_millis(50));
    }

    // The palette lists built-ins with their keys, config actions and modes, and filters.
    e.act(&c, "command-palette", json!({"query": "split"}));
    let items = e.wait(&c, "palette open", |p| p["palette"].as_array().cloned());
    let titles: Vec<&str> = items.iter().map(|x| x.as_str().unwrap()).collect();
    assert!(titles.contains(&"Split Right") && titles.contains(&"Split Down"), "{titles:?}");
    assert!(!titles.contains(&"New Tab"), "query filters: {titles:?}");
    e.act(&c, "test-close-dialog", json!({}));
    e.wait(&c, "palette closed", |p| p["palette"].is_null().then_some(()));
    // Running a palette entry (what Enter does).
    call(&c, "session.rename", json!({"session": "s1", "name": "plain"}));
    e.act(&c, "test-palette", json!({"query": "rename session to x"}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while first_session(&c)["name"] != "renamed-by-lua" {
        assert!(Instant::now() < deadline, "palette entry did not run");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A config action with typed arguments.
    e.act(&c, "needs-arg", json!({"n": 7}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while first_session(&c)["name"] != "n-7" {
        assert!(Instant::now() < deadline, "action with args did not run");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A failing reload keeps the old bindings.
    std::fs::write(e.dir.join("cfg/config.lua"), "this is not lua").unwrap();
    assert_eq!(call(&c, "config.reload", json!({}))["ok"], false);
    e.act(&c, "test-key", json!({"keys": "ctrl+a c"}));
    e.wait(&c, "old bindings still work", |p| (p["tabs"].as_array()?.len() == 3).then_some(()));
}

/// As installed: on the user's own server and with a session bus.
#[test]
fn gui_p16_a_clicked_notification_goes_to_the_terminal_in_any_session() {
    use gtk::{gio, glib::prelude::*};
    let mut e = Env::new(None);
    let bus = e.dir.join("bus");
    // Unlike the normal session bus it starts no services: they would run on
    // the real desktop.
    let conf = e.dir.join("bus.conf");
    std::fs::write(&conf, format!("<busconfig><type>session</type><listen>unix:path={}</listen><policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow receive_type=\"method_call\"/><allow receive_type=\"method_return\"/><allow receive_type=\"error\"/><allow receive_type=\"signal\"/><allow own=\"*\"/></policy></busconfig>", bus.display())).unwrap();
    let _bus = KillOnDrop(Command::new("dbus-daemon").args(["--nofork", "--nopidfile", &format!("--config-file={}", conf.display())]).stdout(Stdio::null()).spawn().expect("dbus-daemon not found"));
    // An app that comes first has no bus at all.
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&bus).is_err() {
        assert!(Instant::now() < deadline, "no bus");
        std::thread::sleep(Duration::from_millis(10));
    }
    e.start_daemon();
    // The default place of the socket, and of the display's.
    std::fs::create_dir(e.dir.join("hearth")).unwrap();
    std::fs::set_permissions(e.dir.join("hearth"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::hard_link(e.sock(), e.dir.join("hearth/server.sock")).unwrap();
    let real = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or("/tmp".into()));
    let name = format!("broadway{}.socket", e.display + 1);
    std::os::unix::fs::symlink(real.join(&name), e.dir.join(&name)).unwrap();
    let start = |e: &Env| {
        let mut cmd = Command::new(bin("hearth-app"));
        cmd.args(["--remote-control", "--session", "s1"]).envs(e.envs()).env("SSH_AUTH_SOCK", "/run/now").env("XDG_RUNTIME_DIR", &e.dir);
        for k in ["HEARTH_RUNTIME_DIR", "HEARTH_SOCKET", "HEARTH_SERVER"] {
            cmd.env_remove(k);
        }
        cmd.stderr(std::fs::File::create(e.dir.join("app.log")).unwrap()).spawn().unwrap()
    };
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({}));
    let ids = call(&c, "session.create", json!({}));
    let (s2, b2) = (ids["session"].as_str().unwrap().to_string(), ids["block"].as_str().unwrap().to_string());
    // Hidden by another pane there, and another tab is open.
    let side = call(&c, "block.split", json!({"block": b2, "direction": "right"}))["block"].clone();
    call(&c, "block.zoom", json!({"block": side}));
    let other = call(&c, "window.create", json!({"session": s2}))["block"].as_str().unwrap().to_string();
    e.app = Some(start(&e));
    e.wait_app(&c);
    e.wait(&c, "first session", |p| (p["session"] == "s1").then_some(()));
    // A program in a session that is not shown needs something.
    send(&c, &b2, "printf '\\033]7501;state=blocked:app=deployer:msg=QXBwcm92ZSBkZXBsb3k/\\033\\\\'; sleep 60");
    e.wait(&c, "notification from the other session", |p| p["notified"].as_array()?.iter().any(|n| n.as_str().unwrap_or("").contains("deployer needs your attention | Approve deploy?")).then_some(()));
    send(&c, &other, "printf '\\033]9;hello\\007'");
    let hello = |p: &Value| p["notified"].as_array().is_some_and(|n| n.iter().any(|n| n.as_str().unwrap().ends_with("| hello")));
    e.wait(&c, "the other tab's message", |p| hello(p).then_some(()));
    // What GNOME Shell does when it is clicked.
    let conn = gio::DBusConnection::for_address_sync(&format!("unix:path={}", bus.display()), gio::DBusConnectionFlags::AUTHENTICATION_CLIENT | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION, None, gio::Cancellable::NONE).unwrap();
    let target = vec![format!("1/{b2}/local").to_variant()];
    let none = std::collections::HashMap::<String, gtk::glib::Variant>::new();
    conn.call_sync(Some("dev.hearth.Hearth"), "/dev/hearth/Hearth", "org.freedesktop.Application", "ActivateAction", Some(&("focus-block", target, none).to_variant()), None, gio::DBusCallFlags::NONE, 5000, gio::Cancellable::NONE).unwrap();
    e.wait(&c, "the terminal that asked", |p| (p["session"] == s2.as_str() && p["focused"] == b2.as_str() && p["panes"][&b2]["mapped"] == true && p["panes"][&b2]["focused"] == true).then_some(()));
    // Nobody has seen the other tab.
    let p = e.probe(&c);
    assert!(hello(&p), "{}", p["notified"]);
    // New terminals get the login's variables from the app, not the server's.
    e.act(&c, "new-tab", json!({}));
    let b = e.wait(&c, "new tab", |p| p["focused"].as_str().filter(|b| *b != b2).map(String::from));
    send(&c, &b, "echo agent$SSH_AUTH_SOCK");
    wait_server_text(&c, &b, "agent/run/now");
    // Started again: a second window of the same process.
    let mut second = start(&e);
    let deadline = Instant::now() + Duration::from_secs(10);
    while second.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the second one kept running");
        std::thread::sleep(Duration::from_millis(20));
    }
    while e.act(&c, "test-key", json!({"keys": "x"})) != 2 {
        assert!(Instant::now() < deadline, "no second window");
        std::thread::sleep(Duration::from_millis(50));
    }
    // And over D-Bus, as `gapplication launch` does.
    let none = std::collections::HashMap::<String, gtk::glib::Variant>::new();
    conn.call_sync(Some("dev.hearth.Hearth"), "/dev/hearth/Hearth", "org.freedesktop.Application", "Activate", Some(&(none,).to_variant()), None, gio::DBusCallFlags::NONE, 5000, gio::Cancellable::NONE).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while call(&c, "server.status", json!({}))["clients"].as_array().map_or(0, |v| v.iter().filter(|x| x["kind"] == "app").count()) < 3 {
        assert!(Instant::now() < deadline, "no third window: {}", call(&c, "server.status", json!({})));
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn gui_p16_status_indicators_notifications_bell_and_clipboard() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({}));
    let b = ids["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));

    // Records live until the shell prompt returns, so the program keeps running.
    send(&c, &b, "printf '\\033]7501;state=working:msg=QnVpbGRpbmc=\\033\\\\'; sleep 60");
    let p = e.wait(&c, "working indicator", |p| (p["tabs"][0]["loading"] == true).then(|| p.clone()));
    assert_eq!(p["panes"][&b]["status"], "● working");

    // Move to another tab so the pane is out of sight, then block.
    e.act(&c, "new-tab", json!({}));
    e.wait(&c, "second tab selected", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    call(&c, "terminal.send_keys", json!({"block": b, "keys": ["C-c"]}));
    send(&c, &b, "printf '\\033]7501;state=blocked:app=deployer:msg=QXBwcm92ZSBkZXBsb3k/\\033\\\\'; printf '\\a'; sleep 60");
    let p = e.wait(&c, "blocked indicator and notification", |p| {
        (p["tabs"][0]["indicator"] == "blocked" && p["notified"].as_array()?.iter().any(|n| n.as_str().unwrap_or("").contains("deployer needs your attention | Approve deploy?"))).then(|| p.clone())
    });
    assert_eq!(p["tabs"][0]["loading"], false);
    assert_eq!(p["tabs"][0]["needs_attention"], true, "bell in a hidden tab marks it");
    assert_eq!(p["panes"][&b]["status"], "● blocked");
    // The question is answered somewhere else: it is taken back.
    let told = |p: &Value| p["notified"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().starts_with(&format!("{b}: ")));
    call(&c, "terminal.send_keys", json!({"block": b, "keys": ["C-c"]}));
    e.wait(&c, "the notification taken back", |p| (!told(p)).then_some(()));
    // So is one of a pane that is closed. What a program says as it ends stays.
    let about = |p: &Value, b: &str| p["notified"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().starts_with(&format!("{b}: ")));
    let says = |what: &str, then: &str| call(&c, "terminal.run", json!({"placement": "session", "close_on_exit": true, "command": ["sh", "-c", format!("sleep 1; printf '\\033]{what}\\007'; {then}")]}))["block"].as_str().unwrap().to_string();
    let hello = says("9;hello", "exit");
    let gone = says("7501;state=blocked", "exec cat");
    e.wait(&c, "both notifications", |p| (about(p, &gone) && about(p, &hello)).then_some(()));
    call(&c, "block.close", json!({"block": gone}));
    let p = e.wait(&c, "that one taken back", |p| (!about(p, &gone)).then(|| p.clone()));
    assert!(about(&p, &hello), "{}", p["notified"]);
    assert!(call(&c, "session.bootstrap", json!({"subscribe": false}))["sessions"].as_array().unwrap().iter().all(|s| s["blocks"][&hello].is_null()));
    // Selecting the tab clears the attention mark.
    e.act(&c, "prev-tab", json!({}));
    e.wait(&c, "attention cleared", |p| (p["tabs"][0]["selected"] == true && p["tabs"][0]["needs_attention"] == false).then_some(()));

    // OSC 52 from a program reaches the desktop clipboard.
    call(&c, "terminal.send_keys", json!({"block": b, "keys": ["C-c"]}));
    // Right after Ctrl+C bash may lose the first letter.
    e.wait(&c, "the prompt", |p| pane_text(p, &b).trim_end().ends_with('$').then_some(()));
    send(&c, &b, "printf '\\033]52;c;%s\\a' $(printf 'from-osc52' | base64)");
    e.wait(&c, "clipboard toast", |p| p["clipboard_note"].as_str().filter(|s| s.contains(&b)).map(|_| ()));
    e.act(&c, "test-clipboard", json!({}));
    e.wait(&c, "clipboard content", |p| p["log"].as_array()?.iter().any(|l| l == "clipboard=from-osc52").then_some(()));
    // Copy with nothing selected leaves it as it is.
    e.act(&c, "copy", json!({}));
    std::thread::sleep(Duration::from_millis(300));
    e.act(&c, "test-clipboard", json!({}));
    let read = |p: &Value| Some(p["log"].as_array()?.iter().filter_map(|l| l.as_str()?.strip_prefix("clipboard=")).map(String::from).collect::<Vec<_>>());
    let all = e.wait(&c, "read again", |p| read(p).filter(|l| l.len() > 1));
    assert_eq!(all.last().unwrap(), "from-osc52");

    // A pane closed elsewhere disappears.
    call(&c, "block.close", json!({"block": b}));
    e.wait(&c, "pane removed after close", |p| p["panes"].get(&b).is_none().then_some(()));
}

#[test]
fn gui_remote_control_is_off_unless_enabled() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({}));
    e.start_app(&[]);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let list = call(&c, "client.list", json!({}));
        if let Some(app) = list.as_array().unwrap().iter().find(|x| x["kind"] == "app") {
            assert_eq!(app["remote_control"], false);
            break;
        }
        assert!(Instant::now() < deadline, "app did not connect");
        std::thread::sleep(Duration::from_millis(50));
    }
    let r = c.call("client.action", json!({"action": "new-tab", "args": {}}));
    assert_eq!(r.unwrap_err().code, "not_ready", "no app may accept client.action without opting in");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(first_session(&c)["windows"].as_array().unwrap().len(), 1);
}

#[test]
fn gui_p03_recorded_programs_match_in_vte_live_and_after_reopening() {
    let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../hearthd/tests/corpus");
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"name": "rec"}));
    let b = ids["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control", "--session", "rec"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"][&b]["sub"].is_u64().then_some(()));
    for (i, name) in ["vim", "less", "nano", "whiptail", "progress", "git-log"].iter().enumerate() {
        let f = corpus.join(format!("{name}.vt"));
        assert!(f.exists(), "{} missing", f.display());
        // Reset the character set and colors so the marker prints as text.
        // The recordings ask the terminal questions; the server's answers
        // arrive as input, so swallow them before the next command, and do not
        // echo them, which would write on the screen at a random moment.
        send(&c, &b, &format!("clear; stty -echo; cat '{}'; read -rs -t 1 -d '' _; printf '\\033(B\\033[0m\\n'; echo END-$(({i}+100))", f.display()));
        wait_server_text(&c, &b, &format!("END-{}", i + 100));
        assert_same_screen(&mut e, &c, &b);
    }
    // Leave it inside vim's alternate screen, then reopen the app.
    send(&c, &b, &format!("clear; stty -echo; head -c 20000 '{}'; sleep 600", corpus.join("vim.vt").display()));
    std::thread::sleep(Duration::from_millis(500));
    assert_same_screen(&mut e, &c, &b);
    e.stop_app();
    e.start_app(&["--remote-control", "--session", "rec"]);
    e.wait_app(&c);
    assert_same_screen(&mut e, &c, &b);
}

#[test]
fn gui_reading_further_up_is_not_disturbed_by_output() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 300; echo top-done; while read x; do echo got-$x; done"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    wait_server_text(&c, &b, "top-done");
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| pane_text(p, &b).contains("top-done").then_some(()));
    let rows = e.probe(&c)["panes"][&b]["rows"].clone();
    e.act(&c, "find", json!({"text": "120"}));
    let at = |p: &Value| p["panes"][&b]["scroll"].as_f64().filter(|s| *s < 125.0);
    // The find bar takes some rows, which moves the view as well.
    let before = e.wait(&c, "scrolled up", |p| at(p).filter(|_| p["panes"][&b]["rows"] != rows && p["panes"][&b]["pty"][1] == p["panes"][&b]["rows"]));
    send(&c, &b, "one");
    wait_server_text(&c, &b, "got-one");
    let bytes = |p: &Value| p["panes"][&b]["offset"].as_u64();
    let end = call(&c, "terminal.capture", json!({"block": b}))["offset"].as_u64();
    e.wait(&c, "output taken", |p| (bytes(p) >= end).then_some(()));
    // The widget works through what it was given a moment later.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(at(&e.probe(&c)), Some(before));
}

#[test]
fn gui_plain_addresses_are_links_and_dropped_files_become_paths() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let script = r"printf 'see https://example.com/a_(b)?q=1. or\n(http://localhost:3000/x)\n\033]8;;https://marked.example\033\\here\033]8;;\033\\ plain\n'";
    // One on a row, one over two at least.
    let (long, longer) = (format!("https://example.com/{}", "a-path/".repeat(10)), format!("https://example.com/{}(x)", "a-path/".repeat(40)));
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", format!("{script}; echo {long}.; echo '({longer})'; echo https://.; exec cat")]}));
    let b = ids["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (pane_text(p, &b).contains("\nhttps://.") && p["panes"][&b]["sub"].is_u64()).then_some(()));
    for (row, col, want) in [(0, 10, "https://example.com/a_(b)?q=1"), (0, 1, "none"), (1, 5, "http://localhost:3000/x"), (2, 1, "https://marked.example"), (2, 7, "none"), (3, 60, &long), (4, 20, &longer), (5, 3, &longer), (7, 3, "none")] {
        e.act(&c, "test-link-at", json!({"row": row, "col": col}));
        let p = e.probe(&c);
        assert_eq!(p["log"].as_array().unwrap().last().unwrap(), &json!(format!("link {want}")), "row {row} col {col}");
    }
    e.act(&c, "test-drop", json!({"files": ["/tmp/a b", "/tmp/it's"]}));
    wait_server_text(&c, &b, r"'/tmp/a b' '/tmp/it'\''s'");
}

#[test]
fn gui_p08_the_session_menu_switches_between_servers() {
    let mut far = Env::new(Some("hearth.bind('ctrl+shift+y', 'close-tab')"));
    far.start_daemon();
    let there = format!("unix:{}", far.sock().display());
    let mut e = Env::new(Some(&format!("hearth.host{{ name = 'far', address = '{there}' }}\nhearth.bind('ctrl+shift+y', 'new-tab')\nhearth.bind('ctrl+shift+u', 'toggle-remote-control')")));
    e.start_daemon();
    let screen = Screen::new(e.display);
    let ((near_c, _rx), (far_c, _far_rx)) = (e.client(), far.client());
    let terminal = |c: &Client, name: &str| {
        let ids = call(c, "session.create", json!({"name": name, "command": ["sh", "-c", format!("echo this-is-{name}; exec cat")]}));
        (ids["session"].as_str().unwrap().to_string(), ids["block"].as_str().unwrap().to_string())
    };
    let ((_, near), (far_s, far_b)) = (terminal(&near_c, "near"), terminal(&far_c, "far"));
    e.start_app(&["--remote-control"]);
    e.wait_app(&near_c);
    e.wait(&near_c, "the near terminal", |p| pane_text(p, &near).contains("this-is-near").then_some(()));
    for (host, c, b, text) in [(there.as_str(), &far_c, &far_b, "far"), ("local", &near_c, &near, "near"), (there.as_str(), &far_c, &far_b, "far")] {
        let from = if text == "far" { &near_c } else { &far_c };
        e.wait(from, "the host list", |p| (p["hosts"].as_array()?.len() == 1).then_some(()));
        e.act(from, "test-session-menu", json!({"row": format!("host:{host}")}));
        let deadline = Instant::now() + Duration::from_secs(10);
        let has_app = || call(c, "server.status", json!({}))["clients"].as_array().unwrap().iter().any(|c| c["kind"] == "app");
        while !has_app() {
            assert!(Instant::now() < deadline, "the app did not come to {host}; {}", e.app_log());
            std::thread::sleep(Duration::from_millis(50));
        }
        // Remote control was for the server before.
        std::thread::sleep(Duration::from_millis(300));
        assert!(c.call("client.action", json!({"action": "test-type", "args": {"text": ""}})).is_err());
        screen.key('U' as u32, CTRL | SHIFT);
        while c.call("client.action", json!({"action": "test-type", "args": {"text": ""}})).is_err() {
            assert!(Instant::now() < deadline, "the app did not come to {host}; {}", e.app_log());
            std::thread::sleep(Duration::from_millis(50));
        }
        let p = e.wait(c, text, |p| (pane_text(p, b).contains(&format!("this-is-{text}")) && p["panes"][b]["sub"].is_u64()).then(|| p.clone()));
        assert_eq!((p["host"].as_str(), p["panes"].as_object().unwrap().len()), (Some(host), 1), "{p}");
        // Typing goes there, and only there.
        e.act(c, "test-type", json!({"text": format!("typed-{text}\r")}));
        wait_server_text(c, b, &format!("typed-{text}"));
    }
    assert!(!server_text(&near_c, &near).contains("typed-far"));
    // The keys of this computer, on the other server.
    e.act(&far_c, "test-key", json!({"keys": "ctrl+shift+y"}));
    e.wait(&far_c, "a second tab", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    let windows = call(&far_c, "session.bootstrap", json!({}))["sessions"].as_array().unwrap().iter().find(|s| s["id"] == far_s.as_str()).unwrap()["windows"].as_array().unwrap().len();
    assert_eq!(windows, 2);
}

#[test]
fn gui_real_key_presses_reach_the_terminal() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    // Echoes each byte it gets, in hex.
    let raw = "stty raw -echo; echo ready; while true; do dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d '\\n'; done";
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", raw]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "ready", |p| (pane_text(p, &b).contains("ready") && p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    // Letters, Enter, Ctrl+C, Up, Shift+Tab, Backspace.
    for (sym, mods) in [('a' as u32, 0), ('A' as u32, SHIFT), (0xff0d, 0), ('c' as u32, CTRL), (0xff52, 0), (0xfe20, SHIFT), (0xff08, 0)] {
        screen.key(sym, mods);
    }
    wait_server_text(&c, &b, "61 41 0d 03 1b 5b 41 1b 5b 5a 7f");
    // Delete, Home, F5, Ctrl+Left, Alt+x, Ctrl+Space, Shift+Enter.
    for (sym, mods) in [(0xffff, 0), (0xff50, 0), (0xffc2, 0), (0xff51, CTRL), ('x' as u32, ALT), (' ' as u32, CTRL), (0xff0d, SHIFT)] {
        screen.key(sym, mods);
    }
    wait_server_text(&c, &b, "7f 1b 5b 33 7e 1b 5b 48 1b 5b 31 35 7e 1b 5b 31 3b 35 44 1b 78 00 0d");
    // A dead accent and a letter are one character.
    screen.key(0xfe51, 0);
    screen.key('e' as u32, 0);
    wait_server_text(&c, &b, "c3 a9");
}

#[test]
fn gui_real_shortcuts_and_mouse_clicks() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "echo pick-this-word; echo go https://example.com/x now; exec cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let right = call(&c, "block.split", json!({"block": b, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let ready = |p: &Value| [&b, &right].iter().all(|b| p["panes"][b.as_str()]["sub"].is_u64() && p["panes"][b.as_str()]["cols"].as_u64() > Some(10));
    e.wait(&c, "both panes", |p| (ready(p) && pane_text(p, &b).contains("now")).then_some(()));
    let window = screen.shown()[0].0;
    // The middle of a cell.
    let cell = |p: &Value, b: &str, col: i64, row: i64| {
        let n = |k: &str, i: usize| p["panes"][b][k][i].as_i64().unwrap();
        ((n("at", 0) + col * n("cell", 0) + n("cell", 0) / 2) as i32, (n("at", 1) + row * n("cell", 1) + n("cell", 1) / 2) as i32)
    };
    // A click moves the focus, and typing follows it.
    for (i, pane) in [&b, &right, &b].into_iter().enumerate() {
        let p = e.probe(&c);
        screen.click(window, cell(&p, pane, 3, 6), 1, 0);
        e.wait(&c, "focus by click", |p| (p["panes"][pane]["focused"] == true).then_some(()));
        screen.text(&format!("to{i}\n"));
        wait_server_text(&c, pane, &format!("to{i}"));
    }
    // Dragging selects, the shortcut copies.
    let p = e.probe(&c);
    screen.drag(window, cell(&p, &b, 5, 0), cell(&p, &b, 9, 0), 1, 0);
    e.wait(&c, "selection", |p| p["panes"][&b]["selection"].as_str().is_some_and(|s| s.starts_with("this")).then_some(()));
    screen.key('C' as u32, CTRL | SHIFT);
    // The key and the question take different ways: ask until it is there.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        e.act(&c, "test-clipboard", json!({}));
        std::thread::sleep(Duration::from_millis(50));
        let p = e.probe(&c);
        if p["log"].as_array().unwrap().iter().any(|l| l.as_str().unwrap().starts_with("clipboard=this")) {
            break;
        }
        assert!(Instant::now() < deadline, "not copied: {}", p["log"]);
    }
    // A link opens with Ctrl only.
    let at = cell(&p, &b, 8, 1);
    screen.click(window, at, 1, 0);
    screen.click(window, at, 1, CTRL);
    let p = e.wait(&c, "link", |p| p["log"].as_array()?.iter().any(|l| l == "open https://example.com/x").then(|| p.clone()));
    assert_eq!(p["log"].as_array().unwrap().iter().filter(|l| l.as_str().unwrap().starts_with("open ")).count(), 1);
    // The right button opens the menu, Escape closes it.
    let before = screen.shown().len();
    screen.click(window, at, 3, 0);
    let until = |what: &str, n: usize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while screen.shown().len() != n {
            assert!(Instant::now() < deadline, "{what}: {:?}", screen.shown());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("menu open", before + 1);
    screen.key(0xff1b, 0);
    until("menu closed", before);
    // A new tab, and typing goes there.
    screen.key('T' as u32, CTRL | SHIFT);
    e.wait(&c, "a new tab", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    let new = e.wait(&c, "its terminal", |p| p["panes"].as_object()?.iter().find(|(id, v)| **id != b && **id != right && v["focused"] == true && v["sub"].is_u64()).map(|(id, _)| id.clone()));
    screen.text("echo in-the-new-tab\n");
    wait_server_text(&c, &new, "in-the-new-tab");
}

#[test]
fn gui_p14_an_action_run_in_the_app_knows_its_terminal() {
    let mut e = Env::new(Some("hearth.action{ name = 'below', run = function(_, ctx) hearth.api.block_split{ block = ctx.block, direction = 'down', command = { 'cat' } } end }\nhearth.bind('ctrl+shift+y', 'below')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"].as_object()?.values().any(|v| v["focused"] == true && v["sub"].is_u64()).then_some(()));
    e.act(&c, "test-key", json!({"keys": "ctrl+shift+y"}));
    e.wait(&c, "the split", |p| (p["panes"].as_object()?.len() == 2).then_some(()));
}

#[test]
fn gui_copy_and_paste_in_the_find_bar_are_about_its_text() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "echo needle; exec cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (pane_text(p, &b).contains("needle") && p["panes"][&b]["focused"] == true).then_some(()));
    screen.key('F' as u32, CTRL | SHIFT);
    e.wait(&c, "the bar", |p| (p["find"]["focused"] == true).then_some(()));
    // It selects its old text as it opens.
    std::thread::sleep(Duration::from_millis(300));
    screen.text("needle");
    e.wait(&c, "found", |p| (p["panes"][&b]["selection"].as_str()?.trim_end() == "needle").then_some(()));
    for key in ['A', 'C', 'V', 'V'] {
        screen.key(if key == 'A' { 'a' as u32 } else { key as u32 }, if key == 'A' { CTRL } else { CTRL | SHIFT });
    }
    // Twice in the bar now, so not found, and nothing went to the terminal.
    e.wait(&c, "pasted into the bar", |p| (p["find"]["missing"] == true).then_some(()));
    assert_eq!(server_text(&c, &b).matches("needle").count(), 1);
}

#[test]
fn gui_a_window_keeps_its_session_and_tab_when_the_server_is_stopped() {
    let mut e = Env::new(None);
    e.start_daemon_with(&[]);
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"name": "mail"}));
    let ids = call(&c, "session.create", json!({"name": "work"}));
    call(&c, "window.create", json!({"session": ids["session"]}));
    e.start_app(&["--remote-control", "--session", "work"]);
    e.wait_app(&c);
    e.wait(&c, "two tabs", |p| (p["tabs"].as_array()?.len() == 2).then_some(()));
    e.act(&c, "next-tab", json!({}));
    let place = |p: &Value| (p["session"].clone(), p["tabs"].as_array().unwrap().iter().position(|t| t["selected"] == true));
    e.wait(&c, "the second tab", |p| (place(p) == (ids["session"].clone(), Some(1))).then_some(()));
    call(&c, "server.stop", json!({"force": true}));
    let _ = e.daemon.take().unwrap().wait();
    e.start_daemon_with(&[]);
    let (c, _rx) = e.client();
    e.wait_app(&c);
    let p = e.wait(&c, "attached", |p| p["panes"].as_object()?.values().any(|v| v["sub"].is_u64()).then(|| p.clone()));
    assert_eq!(place(&p), (ids["session"].clone(), Some(1)));
}

#[test]
fn gui_a_stopped_server_is_not_started_again_unasked() {
    // Here, and at the other end of ssh, which starts one when it is reached.
    for far in [false, true] {
        let mut e = Env::new(None);
        e.start_daemon();
        let (c, _rx) = e.client();
        // Writes down each login.
        let (ssh, logins) = (e.dir.join("login"), e.dir.join("logins"));
        std::fs::write(&ssh, format!("#!/bin/sh\necho x >> {}\nexec {} proxy\n", logins.display(), bin("hearth").display())).unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let host = format!("cmd:{}", ssh.display());
        let args = ["--remote-control", "--host", &host];
        e.start_app(&args[..if far { 3 } else { 1 }]);
        e.wait_app(&c);
        let screen = Screen::new(e.display);
        e.wait(&c, "attached", |p| p["panes"].as_object()?.values().any(|v| v["sub"].is_u64()).then_some(()));
        let both = |c: &Client| {
            let end = Instant::now() + Duration::from_secs(10);
            while call(c, "client.list", json!({})).as_array().unwrap().iter().filter(|x| x["kind"] == "app").count() < 2 {
                assert!(Instant::now() < end, "one window is not connected, far: {far}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        e.act(&c, "new-window", json!({}));
        both(&c);
        // It asks for events right after it is connected.
        std::thread::sleep(Duration::from_secs(1));
        call(&c, "server.stop", json!({"force": true}));
        let _ = e.daemon.take().unwrap().wait();
        std::thread::sleep(Duration::from_secs(3));
        assert!(std::os::unix::net::UnixStream::connect(e.sock()).is_err(), "it runs again, far: {far}");
        if far {
            // Each may ask for a password.
            assert_eq!(std::fs::read_to_string(&logins).unwrap(), "x\nx\n");
        } else {
            // The app goes on when it is there again.
            e.start_daemon();
            let (c, _rx) = e.client();
            e.wait_app(&c);
            call(&c, "server.stop", json!({"force": true}));
            let _ = e.daemon.take().unwrap().wait();
            std::thread::sleep(Duration::from_secs(1));
        }
        // Started from one window: Reconnect in the palette. The other follows.
        screen.key('p' as u32, CTRL | SHIFT);
        std::thread::sleep(Duration::from_millis(500));
        screen.text("Reconnect\n");
        let end = Instant::now() + Duration::from_secs(10);
        while std::os::unix::net::UnixStream::connect(e.sock()).is_err() {
            assert!(Instant::now() < end, "not started, far: {far}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let (c, _rx) = e.client();
        both(&c);
    }
}

/// The middle of a cell of a pane, on its window.
fn cell_at(p: &Value, b: &str, col: i64, row: i64) -> (i32, i32) {
    let n = |k: &str, i: usize| p["panes"][b][k][i].as_i64().unwrap();
    ((n("at", 0) + col * n("cell", 0) + n("cell", 0) / 2) as i32, (n("at", 1) + row * n("cell", 1) + n("cell", 1) / 2) as i32)
}

/// A line of a Makefile copied from a window that was opened again.
#[test]
fn gui_tabs_are_copied_as_tabs() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "printf 'all:\\n\\techo building\\n'; cat"]}))["block"].as_str().unwrap().to_string();
    call(&c, "terminal.wait_text", json!({"block": b, "text": "building", "timeout_ms": 5000}));
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let p = e.wait(&c, "attached", |p| pane_text(p, &b).contains("building").then(|| p.clone()));
    screen.drag(screen.shown()[0].0, cell_at(&p, &b, 0, 1), cell_at(&p, &b, 30, 1), 1, 0);
    let got = e.wait(&c, "selected", |p| p["panes"][&b]["selection"].as_str().filter(|s| s.contains("building")).map(String::from));
    assert_eq!(got.trim_end(), "\techo building");
}

/// VTE and the server wrap a tab at the edge in their own ways. A program that
/// asks where the cursor is (fzf) must still draw in the right row.
#[test]
fn gui_tabs_that_wrap_do_not_put_a_program_in_the_wrong_row() {
    tabs_that_wrap("");
    // The width changes while a full-screen program hides them.
    tabs_that_wrap("printf '\\033[?1049hfull'; read x; printf '\\033[?1049l'; ");
}

#[test]
fn gui_a_split_is_half_and_balance_makes_panes_alike() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "a pane", |p| p["panes"].as_object()?.values().any(|x| x["sub"].is_u64() && x["focused"] == true).then_some(()));
    for (action, panes, size) in [("split-down", 2, "rows"), ("split-down", 3, ""), ("balance", 3, "rows"), ("new-tab", 1, ""), ("split-right", 2, "cols")] {
        e.act(&c, action, json!({}));
        e.wait(&c, action, |p| {
            let there: Vec<_> = p["panes"].as_object()?.values().filter(|x| x["mapped"] == true && x["sub"].is_u64()).collect();
            let sizes: Vec<i64> = there.iter().filter_map(|x| x[size].as_i64()).collect();
            (there.len() == panes && sizes.iter().max().zip(sizes.iter().min()).is_none_or(|(a, b)| a - b <= 1)).then_some(())
        });
    }
}

/// Escape would do nothing, and what is pasted would go into the shell.
#[test]
fn gui_the_find_bar_keeps_the_keyboard_after_a_click_on_its_arrows() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "seq -f row-%g 200; exec cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| pane_text(p, &b).contains("row-200").then_some(()));
    let window = screen.shown()[0].0;
    screen.key('F' as u32, CTRL | SHIFT);
    e.wait(&c, "the bar", |p| (p["find"]["focused"] == true).then_some(()));
    // In row 200, and far above it in row 100.
    screen.text("00");
    let first = e.wait(&c, "typed", |p| (p["find"]["text"] == "00" && p["panes"][&b]["selected"] == true).then(|| p["panes"][&b]["scroll"].clone()));
    // The bar slides open first.
    std::thread::sleep(Duration::from_millis(600));
    screen.click(window, (685, 135), 1, 0);
    e.wait(&c, "the older one", |p| (p["panes"][&b]["scroll"] != first).then_some(()));
    assert_eq!(e.probe(&c)["find"]["focused"], true);
    screen.key(0xff1b, 0);
    e.wait(&c, "closed", |p| (p["find"]["open"] == false).then_some(()));
}

#[test]
fn gui_a_reload_tells_what_it_did_not_take() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    for (config, told) in [("hearth.set{ background = 'blue' }", "Configuration reloaded, but: "), ("", "Configuration reloaded")] {
        std::fs::write(e.dir.join("cfg/config.lua"), config).unwrap();
        e.act(&c, "reload-config", json!({}));
        let last = |p: &Value| p["log"].as_array()?.last()?.as_str().map(String::from);
        let said = e.wait(&c, "the message", |p| last(p).filter(|l| if config.is_empty() { l == told } else { l.starts_with(told) }));
        assert!(config.is_empty() || said.contains("background"), "{said}");
    }
}

/// A dialog shows its content two frames after it opens. What is typed until
/// then belongs to it.
#[test]
fn gui_what_is_typed_while_a_dialog_opens_goes_there() {
    let mut e = Env::new(Some("hearth.bind('alt+j', 'switch-session') hearth.bind('alt+r', 'rename-tab')"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let a = call(&c, "session.create", json!({"name": "one", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let b = call(&c, "session.create", json!({"name": "two", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--session", "one"]);
    e.wait_app(&c);
    for (to, name) in [(&a, "one"), (&b, "two"), (&a, "one"), (&b, "two")] {
        e.wait(&c, "a session", |p| p["panes"].as_object()?.values().any(|x| x["sub"].is_u64() && x["focused"] == true).then_some(()));
        if e.probe(&c)["panes"][to].is_object() {
            continue;
        }
        let keys: Vec<(u32, i32)> = name.chars().map(|c| (c as u32, 0)).collect();
        screen.typed_at_once(&[&[('j' as u32, ALT)], &keys[..], &[(0xff0d, 0)]].concat());
        e.wait(&c, "the session typed", |p| (p["panes"][to].is_object() && p["dialog"] == false).then_some(()));
    }
    // Every dialog, not only this one.
    e.wait(&c, "the pane", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    screen.typed_at_once(&[('r' as u32, ALT), ('x' as u32, 0), ('y' as u32, 0), (0xff0d, 0)]);
    e.wait(&c, "the tab's name", |p| (p["tabs"][0]["title"] == "xy" && p["dialog"] == false).then_some(()));
}

/// Nothing is fetched from the server when the rows are the same ones: with a
/// long history on a slow link the first key would wait for it.
#[test]
fn gui_a_key_after_a_split_fetches_the_screen_only_when_rows_moved() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let sh = "for n in 1 2 3 4 5 6; do printf 'file-%d\\tother-%d\\tthird-%d\\n%0150d\\n' $n $n $n $n; done; printf 'prompt> '; exec cat";
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", sh]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| pane_text(p, &b).contains("prompt>").then_some(()));
    e.act(&c, "split-right", json!({}));
    e.wait(&c, "split", |p| (p["panes"].as_object()?.len() == 2 && p["panes"][&b]["cols"].as_i64()? < 70).then_some(()));
    std::thread::sleep(Duration::from_millis(900));
    e.act(&c, "focus-left", json!({}));
    e.wait(&c, "focus", |p| (p["panes"][&b]["focused"] == true).then_some(()));
    let before = e.probe(&c)["panes"][&b]["fed"][0].clone();
    screen.text("xyz");
    e.wait(&c, "what was typed", |p| pane_text(p, &b).contains("prompt> xyz").then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(e.probe(&c)["panes"][&b]["fed"][0], before);
}

fn tabs_that_wrap(program: &str) {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let sh = "for n in 44 46 48 50 52; do printf '%050d\\t%0*d\\n' 0 $n 0; done; printf 'prompt> '; PROGRAM read x; stty raw -echo; printf '\\033[6n'; IFS='[;' read -rsd R _ r c; printf \"\\033[${r};1HMARK\"; exec cat".replace("PROGRAM", program);
    let b = call(&c, "session.create", json!({"command": ["bash", "-c", sh]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| pane_text(p, &b).contains(if program.is_empty() { "prompt>" } else { "full" }).then_some(()));
    e.act(&c, "split-right", json!({}));
    e.wait(&c, "split", |p| (p["panes"].as_object()?.len() == 2 && p["panes"][&b]["cols"].as_i64()? < 70).then_some(()));
    // Half is 56 columns, a tab stop: no tab crosses that edge.
    e.act(&c, "test-drag", json!({"path": "", "ratio": 0.47}));
    e.wait(&c, "an edge between tab stops", |p| p["panes"][&b]["cols"].as_i64().filter(|n| (50..56).contains(n)).map(|_| ()));
    std::thread::sleep(Duration::from_millis(500));
    e.act(&c, "focus-left", json!({}));
    e.wait(&c, "focus", |p| (p["panes"][&b]["focused"] == true).then_some(()));
    if !program.is_empty() {
        screen.key(0xff0d, 0);
        e.wait(&c, "the program gone", |p| pane_text(p, &b).contains("prompt>").then_some(()));
        // The app has just asked the server, and asks again after 0.2 s.
        std::thread::sleep(Duration::from_millis(300));
    }
    screen.key(0xff0d, 0);
    e.wait(&c, "the mark below the prompt", |p| pane_text(p, &b).contains("prompt>\nMARK").then_some(()));
}

#[test]
fn gui_the_window_by_hand() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    // Shows what it gets; then reports of the mouse as well.
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 300; echo last-line; stty -echo; read x; printf '\\033[?1000h\\033[?1006hmouse-on\\n'; cat -v"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let p = e.wait(&c, "attached", |p| (pane_text(p, &b).contains("last-line") && p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then(|| p.clone()));
    let window = screen.shown()[0].0;
    let scroll = |p: &Value| p["panes"][&b]["scroll"].as_f64().unwrap();
    // The wheel looks back; typing returns to the end.
    let end = scroll(&p);
    screen.wheel(window, cell_at(&p, &b, 5, 5), true, 5);
    e.wait(&c, "scrolled back", |p| (scroll(p) < end - 5.0).then_some(()));
    screen.text("\n");
    wait_server_text(&c, &b, "mouse-on");
    e.wait(&c, "at the end", |p| (scroll(p) > end - 1.0).then_some(()));
    // A program that wants the mouse gets it.
    screen.click(window, cell_at(&p, &b, 3, 2), 1, 0);
    screen.wheel(window, cell_at(&p, &b, 3, 2), true, 1);
    screen.text("\n");
    wait_server_text(&c, &b, "^[[<0;4;3M^[[<0;4;3m^[[<64;4;3M");
    // The palette by keyboard, and back in the terminal.
    let panes = |p: &Value| p["panes"].as_object().unwrap().len();
    screen.key('P' as u32, CTRL | SHIFT);
    e.wait(&c, "palette to leave", |p| p["palette"].is_array().then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    screen.key(0xff1b, 0);
    e.wait(&c, "palette closed by Escape", |p| (p["dialog"] == false && p["panes"][&b]["focused"] == true).then_some(()));
    screen.key('P' as u32, CTRL | SHIFT);
    e.wait(&c, "palette", |p| p["palette"].is_array().then_some(()));
    screen.text("split right");
    e.wait(&c, "only that one", |p| (p["palette"].as_array()?.len() == 1).then_some(()));
    screen.text("\n");
    let right = e.wait(&c, "split", |p| if panes(p) == 2 { p["panes"].as_object()?.iter().find(|(id, v)| **id != b && v["focused"] == true && v["sub"].is_u64()).map(|(id, _)| id.clone()) } else { None });
    screen.text("echo typed-$((40+2))\n");
    wait_server_text(&c, &right, "typed-42");
    // The divider follows the mouse.
    let ratio = || call(&c, "session.bootstrap", json!({}))["sessions"][0]["windows"][0]["layout"]["ratio"].as_f64().unwrap();
    let before = ratio();
    let p = e.wait(&c, "laid out", |p| (p["panes"][&right]["cols"].as_u64() > Some(20)).then(|| p.clone()));
    let (x, y) = (p["panes"][&right]["at"][0].as_i64().unwrap() as i32, p["panes"][&right]["at"][1].as_i64().unwrap() as i32 + 60);
    screen.drag(window, (x - 3, y), (x - 200, y), 1, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ratio() > before - 0.05 {
        assert!(Instant::now() < deadline, "the divider stayed at {before}: {}", ratio());
        std::thread::sleep(Duration::from_millis(50));
    }
    // What was selected is pasted by the middle button.
    let p = e.probe(&c);
    let row = pane_text(&p, &right).lines().position(|l| l == "typed-42").unwrap() as i64;
    screen.drag(window, cell_at(&p, &right, 0, row), cell_at(&p, &right, 8, row), 1, 0);
    e.wait(&c, "selection", |p| p["panes"][&right]["selection"].as_str().is_some_and(|s| s.starts_with("typed-4")).then_some(()));
    screen.text("echo again-");
    screen.click(window, cell_at(&p, &right, 5, row + 3), 2, 0);
    wait_server_text(&c, &right, "echo again-typed-4");
}

#[test]
fn gui_dialogs_tabs_and_menus_by_hand() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "echo first; exec cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let p = e.wait(&c, "attached", |p| (pane_text(p, &b).contains("first") && p["panes"][&b]["focused"] == true && p["panes"][&b]["sub"].is_u64()).then(|| p.clone()));
    let window = screen.shown()[0].0;
    // The first pane entry of the menu: under the four for editing.
    screen.click(window, cell_at(&p, &b, 10, 5), 3, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while screen.shown().len() < 2 {
        assert!(Instant::now() < deadline, "no menu");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    // The menu has the keyboard: no shortcut acts on the terminal behind it.
    screen.key('T' as u32, CTRL | SHIFT);
    (0..5).for_each(|_| screen.key(0xff54, 0));
    screen.key(0xff0d, 0);
    let two = e.wait(&c, "split from the menu", |p| (p["panes"].as_object()?.len() == 2).then(|| p.clone()));
    assert_eq!(two["tabs"].as_array().unwrap().len(), 1);
    let right = two["panes"].as_object().unwrap().keys().find(|k| **k != b).unwrap().clone();
    e.wait(&c, "its prompt", |p| (p["panes"][&right]["focused"] == true && pane_text(p, &right).contains('$')).then_some(()));
    // A program runs in it: closing asks, and Escape keeps it.
    screen.text("sleep 100\n");
    let deadline = Instant::now() + Duration::from_secs(5);
    while call(&c, "block.info", json!({"block": right}))["process"]["name"] != "sleep" {
        assert!(Instant::now() < deadline, "sleep did not start");
        std::thread::sleep(Duration::from_millis(30));
    }
    screen.key('W' as u32, CTRL | SHIFT);
    e.wait(&c, "question", |p| (p["dialog"] == true).then_some(()));
    // It takes keys once it is laid out.
    std::thread::sleep(Duration::from_millis(500));
    screen.key(0xff1b, 0);
    e.wait(&c, "kept", |p| (p["dialog"] == false && p["panes"].as_object()?.len() == 2).then_some(()));
    e.wait(&c, "focus is back", |p| (p["panes"][&right]["focused"] == true).then_some(()));
    // A tab, back and forth with the keys, and a name for it.
    screen.key('T' as u32, CTRL | SHIFT);
    e.wait(&c, "second tab", |p| (p["tabs"].as_array()?.len() == 2 && p["tabs"][1]["selected"] == true).then_some(()));
    screen.key(0xff55, CTRL);
    e.wait(&c, "the first again", |p| (p["tabs"][0]["selected"] == true).then_some(()));
    screen.key(0xff56, CTRL);
    e.wait(&c, "and the second", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    e.act(&c, "rename-tab", json!({}));
    e.wait(&c, "asks for a name", |p| (p["dialog"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    screen.text("builds\n");
    e.wait(&c, "named", |p| (p["dialog"] == false && p["tabs"][1]["title"].as_str()?.contains("builds")).then_some(()));
    // The name there is selected: typing replaces it.
    e.act(&c, "rename-tab", json!({}));
    e.wait(&c, "asks again", |p| (p["dialog"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    screen.text("tests\n");
    e.wait(&c, "renamed", |p| (p["dialog"] == false && p["tabs"][1]["title"] == "tests").then_some(()));
    // Typing goes to its terminal afterwards.
    let t = e.wait(&c, "terminal focused", |p| p["panes"].as_object()?.iter().find(|(_, v)| v["focused"] == true && v["sub"].is_u64()).map(|(id, _)| id.clone()));
    screen.text("echo after-$((1+1))\n");
    wait_server_text(&c, &t, "after-2");
}

#[test]
fn gui_the_argument_form_by_keyboard() {
    let mut e = Env::new(Some("hearth.action{ name = 'greet', args = { { name = 'who', required = true }, { name = 'times', type = 'integer' } }, run = function(a, ctx) hearth.api.terminal_send_text{ block = ctx.block, text = a.who .. '-' .. (a.times or 'none') .. '\\n' } end }"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    e.act(&c, "greet", json!({}));
    e.wait(&c, "form", |p| (p["dialog"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    screen.text("ann");
    screen.key(0xff09, 0);
    screen.text("3\n");
    wait_server_text(&c, &b, "ann-3");
}

#[test]
fn gui_closed_terminals_are_freed() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let first = call(&c, "session.create", json!({"command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"].as_object()?.len() == 1).then_some(()));
    // The terminal widget keeps its scrollback in deleted files.
    let fds = format!("/proc/{}/fd", e.app.as_ref().unwrap().id());
    let held = || std::fs::read_dir(&fds).unwrap().flatten().filter(|f| std::fs::read_link(f.path()).is_ok_and(|l| l.to_string_lossy().ends_with("(deleted)"))).count();
    let before = held();
    let mut most = before;
    for _ in 0..4 {
        e.act(&c, "new-tab", json!({}));
        let b = e.wait(&c, "a second tab", |p| p["panes"].as_object().filter(|o| o.len() == 2)?.iter().find(|(id, v)| **id != first && v["focused"] == true && v["sub"].is_u64()).map(|(id, _)| id.clone()));
        send(&c, &b, "seq 1 20000; echo end-$((1+1))");
        e.wait(&c, "its output", |p| pane_text(p, &b).contains("end-2").then_some(()));
        most = most.max(held());
        call(&c, "block.close", json!({"block": b}));
        e.wait(&c, "closed", |p| (p["panes"].as_object()?.len() == 1).then_some(()));
    }
    assert!(most > before, "no scrollback file seen, so this shows nothing");
    let deadline = Instant::now() + Duration::from_secs(5);
    while held() > before {
        assert!(Instant::now() < deadline, "{} files of closed terminals are still open", held() - before);
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn gui_a_large_paste_arrives_whole() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let out = e.dir.join("pasted");
    let script = format!("stty raw -echo; echo ready; head -c 300000 > {}; echo got-it; sleep 60", out.display());
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && pane_text(p, &b).contains("ready")).then_some(()));
    // A program in the pane next to it puts the text in the clipboard.
    let text: String = (0..50000).map(|i| format!("{i:05} ")).collect();
    let src = e.dir.join("text");
    std::fs::write(&src, &text).unwrap();
    let cmd = format!("printf '\\033]52;c;%s\\007' \"$(base64 -w0 {})\"; sleep 60", src.display());
    call(&c, "block.split", json!({"block": b, "direction": "right", "command": ["sh", "-c", cmd]}));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        e.act(&c, "test-clipboard", json!({}));
        std::thread::sleep(Duration::from_millis(100));
        if e.probe(&c)["log"].as_array().unwrap().iter().any(|l| l.as_str().unwrap().len() > 299_000) {
            break;
        }
        assert!(Instant::now() < deadline, "never in the clipboard: {}", e.probe(&c)["clipboard_note"]);
    }
    let start = Instant::now();
    e.act(&c, "paste", json!({"block": b}));
    e.wait(&c, "all of it", |p| pane_text(p, &b).contains("got-it").then_some(()));
    eprintln!("pasted in {:?}", start.elapsed());
    assert!(std::fs::read_to_string(&out).unwrap() == text, "the pasted text is not what was copied");
}

#[test]
fn gui_wide_text_and_hidden_output_keep_their_place() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "stty -echo; printf '1️⃣ ❤️ 👨‍👩‍👧 end-0'; exec cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    // The server and the widget agree on the width of each, restored and live.
    // Ctrl-D has cat write a line that is not finished.
    for (i, text) in ["", "🅱️🅱️⚠️", "一🇸🇬👨‍👩‍👧", "क्ता 1️⃣❤️"].iter().enumerate() {
        let end = format!("end-{i}");
        if i > 0 {
            e.wait(&c, "input", |p| (p["panes"][&b]["sub"].is_u64()).then_some(()));
            call(&c, "terminal.send_text", json!({"block": b, "text": format!("\r{text} {end}\u{4}")}));
        }
        wait_server_text(&c, &b, &end);
        let column = call(&c, "terminal.capture", json!({"block": b}))["cursor"][1].clone();
        e.wait(&c, &format!("column {column} after {text}"), |p| (pane_text(p, &b).contains(&end) && p["panes"][&b]["cursor"][1] == column).then_some(()));
    }
    // Output in a hidden tab: shown at its end afterwards.
    e.act(&c, "new-tab", json!({}));
    let t = e.wait(&c, "second tab", |p| p["panes"].as_object()?.iter().find(|(id, v)| **id != b && v["sub"].is_u64()).map(|(id, _)| id.clone()));
    send(&c, &t, "sleep 0.5; seq 1 5000; echo done-$((1+1))");
    e.act(&c, "prev-tab", json!({}));
    e.wait(&c, "hidden", |p| (p["tabs"][0]["selected"] == true).then_some(()));
    wait_server_text(&c, &t, "done-2");
    e.act(&c, "next-tab", json!({}));
    e.wait(&c, "at its end", |p| {
        let v = &p["panes"][&t];
        (p["tabs"][1]["selected"] == true && pane_text(p, &t).contains("done-2") && v["scroll"].as_f64()? > 4900.0).then_some(())
    });
}

#[test]
fn gui_a_closed_window_is_freed() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 20000; exec cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let pid = e.app.as_ref().unwrap().id();
    let count = |what: &str| std::fs::read_dir(format!("/proc/{pid}/{what}")).unwrap().count();
    let wait_for = |what: &str, ok: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ok() {
            assert!(Instant::now() < deadline, "{what}: windows {:?}, {} files, {} threads", screen.shown(), count("fd"), count("task"));
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    let held = || std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap().flatten().filter(|f| std::fs::read_link(f.path()).is_ok_and(|l| l.to_string_lossy().ends_with("(deleted)"))).count();
    let before = held();
    let main = screen.shown()[0].0;
    for _ in 0..2 {
        // This display gives a window the keyboard on a click.
        screen.click(main, (300, 400), 1, 0);
        std::thread::sleep(Duration::from_millis(100));
        screen.key('N' as u32, CTRL | SHIFT);
        wait_for("a second window", &|| screen.shown().len() == 2);
        let deadline = Instant::now() + Duration::from_secs(8);
        let t = loop {
            let mut all = vec![];
            for v in view(&c).as_array().unwrap() {
                let v = call(&c, "session.view", json!({"session": v["id"]}));
                v["windows"].as_array().unwrap().iter().for_each(|w| leaves(&w["layout"], &mut all));
            }
            if let Some(t) = all.into_iter().find(|t| *t != b) {
                break t;
            }
            assert!(Instant::now() < deadline, "no session of its own");
            std::thread::sleep(Duration::from_millis(30));
        };
        send(&c, &t, "seq 1 20000");
        wait_for("its scrollback", &|| held() > before);
        let (id, [_, _, w, _]) = screen.shown()[1];
        // The palette held its window once.
        screen.key('P' as u32, CTRL | SHIFT);
        std::thread::sleep(Duration::from_millis(1500));
        screen.key(0xff1b, 0);
        std::thread::sleep(Duration::from_millis(500));
        // Its close button. The surface has a shadow around the window.
        screen.click(id, (w - 49, 48), 1, 0);
        wait_for("closed", &|| screen.shown().len() == 1);
        wait_for("its files freed", &|| held() <= before);
        call(&c, "block.close", json!({"block": t}));
    }
}

#[test]
fn gui_every_default_shortcut_by_hand() {
    let mut e = Env::new(Some("hearth.bind('alt+2', 'send-keys', { args = { keys = { 'M-2' } } })"));
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "stty raw -echo; echo ready; cat -v"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true && pane_text(p, &b).contains("ready")).then_some(()));
    let session = first_session(&c)["id"].clone();
    let main = first_session(&c)["windows"][0]["id"].clone();
    let other = call(&c, "window.create", json!({"session": session, "command": ["cat"]}))["window"].clone();
    let at_home = |e: &mut Env| e.wait(&c, "the terminal", |p| (p["tabs"].as_array()?.len() == 2 && p["tabs"][0]["selected"] == true && p["panes"][&b]["focused"] == true).then_some(()));
    e.act(&c, "next-tab", json!({}));
    e.wait(&c, "the second", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    e.act(&c, "prev-tab", json!({}));
    at_home(&mut e);
    // For the program, also with several tabs. Alt+2 is given to it in the config.
    for (i, (sym, mods, sent)) in [(0xff50, CTRL, "^[[1;5H"), (0xff57, CTRL, "^[[1;5F"), ('2' as u32, ALT, "^[2"), ('f' as u32, ALT, "^[f"), (0xffc7, 0, "^[[21~"), (0x20, CTRL, "^@")].into_iter().enumerate() {
        call(&c, "terminal.send_text", json!({"block": b, "text": format!(" {i}:")}));
        wait_server_text(&c, &b, &format!(" {i}:"));
        screen.key(sym, mods);
        wait_server_text(&c, &b, &format!(" {i}:{sent}"));
        at_home(&mut e);
    }
    // Between tabs.
    for (there, back) in [((0xff09, CTRL), (0xfe20, CTRL | SHIFT)), ((0xff56, CTRL), (0xff55, CTRL)), ((0xfe20, CTRL | SHIFT), ('1' as u32, ALT))] {
        screen.key(there.0, there.1);
        e.wait(&c, "the other tab", |p| (p["tabs"][1]["selected"] == true).then_some(()));
        screen.key(back.0, back.1);
        at_home(&mut e);
    }
    // Moving one is kept by the server.
    screen.key(0xff56, CTRL | SHIFT);
    let deadline = Instant::now() + Duration::from_secs(5);
    while first_session(&c)["windows"][0]["id"] != other || first_session(&c)["windows"][1]["id"] != main {
        assert!(Instant::now() < deadline, "the tab did not move");
        std::thread::sleep(Duration::from_millis(30));
    }
    // Letters size, with the keys a keyboard sends for them.
    let font = |p: &Value| (p["panes"][&b]["font_scale"].as_f64().unwrap() * 100.0).round();
    let normal = font(&e.probe(&c));
    screen.key('+' as u32, CTRL | SHIFT);
    e.wait(&c, "bigger", |p| (font(p) != normal).then_some(()));
    screen.key('-' as u32, CTRL);
    e.wait(&c, "as before", |p| (font(p) == normal).then_some(()));
    screen.key('-' as u32, CTRL);
    e.wait(&c, "smaller", |p| (font(p) != normal).then_some(()));
    screen.key('0' as u32, CTRL);
    e.wait(&c, "reset", |p| (font(p) == normal).then_some(()));
    // Panes: split down, over and back, zoom.
    screen.key('E' as u32, CTRL | SHIFT);
    let below = e.wait(&c, "a pane below", |p| p["panes"].as_object()?.iter().find(|(id, v)| **id != b && v["focused"] == true && v["sub"].is_u64()).map(|(id, _)| id.clone()));
    screen.key(0xff52, ALT);
    e.wait(&c, "up", |p| (p["panes"][&b]["focused"] == true).then_some(()));
    screen.key(0xff54, ALT);
    e.wait(&c, "down", |p| (p["panes"][&below]["focused"] == true).then_some(()));
    screen.key('Z' as u32, CTRL | SHIFT);
    e.wait(&c, "zoomed", |p| (p["panes"][&b]["mapped"] == false && p["panes"][&below]["mapped"] == true).then_some(()));
    screen.key('Z' as u32, CTRL | SHIFT);
    e.wait(&c, "both", |p| (p["panes"][&b]["mapped"] == true).then_some(()));
    let before = e.probe(&c)["panes"].as_object().unwrap().len();
    screen.key('D' as u32, CTRL | SHIFT);
    e.wait(&c, "a pane on the right", |p| (p["panes"].as_object()?.len() == before + 1).then_some(()));
    screen.key('S' as u32, CTRL | SHIFT);
    e.wait(&c, "the sessions", |p| (p["dialog"] == true && p["palette"].is_array()).then_some(()));
}

#[test]
fn gui_the_header_by_mouse() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"name": "one", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    call(&c, "session.create", json!({"name": "two", "command": ["cat"]}));
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--session", "one"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["focused"] == true).then_some(()));
    let (window, [_, _, w, _]) = screen.shown()[0];
    // New tab.
    screen.click(window, (117, 48), 1, 0);
    let p = e.wait(&c, "a second tab", |p| (p["tabs"].as_array()?.len() == 2 && p["tabs"][1]["selected"] == true).then(|| p.clone()));
    std::thread::sleep(Duration::from_millis(1500));
    // The surface has a shadow of 25 around the window.
    let bar = 95;
    screen.click(window, (w / 4, bar), 1, 0);
    e.wait(&c, "the first by a click", |p| (p["tabs"][0]["selected"] == true && p["panes"][&b]["focused"] == true).then_some(()));
    let order: Vec<_> = p["tabs"].as_array().unwrap().iter().map(|t| t["window"].clone()).collect();
    screen.drag(window, (w / 4, bar), (w * 3 / 4, bar), 1, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while first_session(&c)["windows"][0]["id"] != order[1] {
        assert!(Instant::now() < deadline, "the tab did not move: {}", first_session(&c)["windows"]);
        std::thread::sleep(Duration::from_millis(30));
    }
    // The close button of a tab asks; Escape keeps it, the button closes it.
    for keep in [true, false] {
        // The dragged tab slides into place first.
        let deadline = Instant::now() + Duration::from_secs(10);
        while e.probe(&c)["dialog"] == false {
            assert!(Instant::now() < deadline, "no question");
            screen.click(window, (w - 47, bar), 1, 0);
            std::thread::sleep(Duration::from_millis(700));
        }
        std::thread::sleep(Duration::from_millis(500));
        if keep {
            screen.key(0xff1b, 0);
        } else {
            // From Cancel to the button next to it.
            screen.key(0xff09, 0);
            screen.key(0xff0d, 0);
        }
        e.wait(&c, "answered", |p| (p["dialog"] == false && p["tabs"].as_array()?.len() == 1 + keep as usize).then_some(()));
    }
    // `b` was in the tab that closed.
    let left = e.probe(&c)["panes"].as_object().unwrap().keys().next().unwrap().clone();
    // The menu, by keyboard. Left with Escape, the terminal has it again.
    screen.click(window, (45, 48), 1, 0);
    e.wait(&c, "the menu", |p| p["keyboard"].as_str().filter(|k| k.starts_with("session:")).map(|_| ()));
    screen.key(0xff1b, 0);
    e.wait(&c, "the terminal again", |p| (p["keyboard"] == "VteTerminal").then_some(()));
    screen.text("typed-after\n");
    wait_server_text(&c, &left, "typed-after");
    screen.click(window, (45, 48), 1, 0);
    e.wait(&c, "the menu again", |p| p["keyboard"].as_str().filter(|k| k.starts_with("session:")).map(|_| ()));
    let one = first_session(&c)["id"].as_str().unwrap().to_string();
    let two = view(&c).as_array().unwrap().iter().find(|s| s["name"] == "two").unwrap()["id"].as_str().unwrap().to_string();
    // Choosing the one shown changes nothing: not even its stream.
    let sub = e.wait(&c, "the keyboard on this session", |p| (p["keyboard"] == format!("session:{one}")).then(|| p["panes"][&left]["sub"].clone()));
    screen.key(0xff0d, 0);
    e.wait(&c, "closed", |p| (p["keyboard"] == "VteTerminal").then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.probe(&c)["panes"][&left]["sub"], sub);
    e.act(&c, "test-session-menu", json!({}));
    e.wait(&c, "the menu", |p| (p["keyboard"] == format!("session:{one}")).then_some(()));
    screen.key(0xff54, 0);
    e.wait(&c, "on the next", |p| (p["keyboard"] == format!("session:{two}")).then_some(()));
    screen.key(0xff0d, 0);
    e.wait(&c, "the other session", |p| (p["session"] == two).then_some(()));
}

/// The pane in use is swapped into a tab that is not shown.
#[test]
fn gui_the_keyboard_stays_in_the_tab_that_is_shown() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let s = call(&c, "session.create", json!({}));
    let first = s["block"].as_str().unwrap().to_string();
    let second = call(&c, "window.create", json!({"session": s["session"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "the keyboard in the second tab", |p| (p["panes"][&second]["focused"] == true).then_some(()));
    call(&c, "block.swap", json!({"block": first, "other": second}));
    let p = e.wait(&c, "the keyboard in the pane that is there now", |p| (p["panes"][&first]["focused"] == true).then(|| p.clone()));
    assert_eq!((&p["focused"], &p["panes"][&first]["mapped"]), (&json!(first), &json!(true)));
    // Also when the tab has only just opened.
    for _ in 0..5 {
        let new = call(&c, "window.create", json!({"session": s["session"]}))["block"].as_str().unwrap().to_string();
        call(&c, "block.swap", json!({"block": first, "other": new}));
        std::thread::sleep(Duration::from_millis(300));
        let p = e.probe(&c);
        let focused = p["focused"].as_str().unwrap();
        assert_eq!(p["panes"][focused]["mapped"], true, "{focused}");
    }
}

/// VTE leaves what it has not read yet when its widget moves.
#[test]
fn gui_output_shows_when_the_layout_changes_at_once() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    // Prints nothing by itself after a resize, which would hide it.
    let s = call(&c, "session.create", json!({"command": ["/bin/cat"]}));
    let block = s["block"].as_str().unwrap().to_string();
    let other = call(&c, "block.split", json!({"block": block, "direction": "right", "command": ["/bin/cat"]}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "both panes", |p| (p["panes"][&block]["mapped"] == true && p["panes"][&other]["mapped"] == true).then_some(()));
    for i in 0..20 {
        let mark = format!("mark-{i}-");
        call(&c, "terminal.send_text", json!({"block": block, "text": format!("{mark}\r")}));
        std::thread::sleep(Duration::from_millis(i % 10 * 2));
        call(&c, "block.swap", json!({"block": block, "other": other}));
        e.wait(&c, &mark, |p| (p["panes"][&block]["text"].as_str()?.matches(&mark).count() == 2).then_some(()));
    }
}

#[test]
fn gui_narrow_splits_come_to_rest() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({}))["block"].as_str().unwrap().to_string();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| (p["panes"][&b]["sub"].is_u64()).then_some(()));
    for n in 2..9 {
        call(&c, "block.split", json!({"block": b, "direction": "right"}));
        e.wait(&c, "the panes", |p| p["panes"].as_object().filter(|o| o.len() == n && o.values().all(|v| v["sub"].is_u64())).map(|_| ()));
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_millis(1500));
    // A pixel is much of a narrow pane: rounding is not a moved divider.
    let before = first_session(&c)["revision"].clone();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(first_session(&c)["revision"], before, "the layout keeps changing");
    // One moved by the server is not sent back either.
    let w = first_session(&c)["windows"][0]["id"].clone();
    call(&c, "layout.set_ratio", json!({"window": w, "path": "", "ratio": 0.7}));
    std::thread::sleep(Duration::from_millis(1000));
    let after = first_session(&c);
    assert!((after["windows"][0]["layout"]["ratio"].as_f64().unwrap() - 0.7).abs() < 0.0001);
    assert_eq!(after["revision"].as_u64().unwrap(), before.as_u64().unwrap() + 1, "sent back");
}

#[test]
fn gui_attention_ends_when_the_tab_is_shown() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "read x; printf '\\a'; exec cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let other = call(&c, "window.create", json!({"session": ids["session"], "command": ["cat"]}))["window"].clone();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.act(&c, "next-tab", json!({}));
    e.wait(&c, "the second tab", |p| (p["tabs"][1]["selected"] == true).then_some(()));
    call(&c, "terminal.send_text", json!({"block": b, "text": "\r"}));
    e.wait(&c, "the mark", |p| (p["tabs"][0]["needs_attention"] == true).then_some(()));
    // Not chosen by the user, but what is left when the other tab closes.
    screen.click(screen.shown()[0].0, (300, 400), 1, 0);
    call(&c, "window.close", json!({"window": other}));
    e.wait(&c, "seen", |p| (p["tabs"].as_array()?.len() == 1 && p["tabs"][0]["needs_attention"] == false).then_some(()));
}

/// Events come before the answer to the app's first question.
#[test]
fn gui_what_happens_while_the_app_connects_is_not_lost() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let s = call(&c, "session.create", json!({"command": ["cat"]}))["session"].clone();
    e.start_app(&["--remote-control"]);
    let connected = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|t| {
        for _ in 0..4 {
            let (c, _rx) = e.client();
            let (s, connected) = (&s, &connected);
            t.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !connected.load(Ordering::Relaxed) && Instant::now() < deadline {
                    call(&c, "session.rename", json!({"session": s, "name": "a"}));
                }
            });
        }
        e.wait_app(&c);
        std::thread::sleep(Duration::from_millis(500));
        connected.store(true, Ordering::Relaxed);
    });
    let p = e.wait(&c, "the tab", |p| (p["tabs"].as_array()?.len() == 1).then(|| p.clone()));
    assert_eq!(p["log"], json!([]));
}

#[test]
fn gui_the_keyboard_stays_when_others_change_the_layout() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["cat"]}));
    let a = ids["block"].as_str().unwrap().to_string();
    let b = call(&c, "block.split", json!({"block": a, "direction": "right", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    e.wait(&c, "both shown", |p| [&a, &b].iter().all(|x| p["panes"][x]["sub"].is_u64()).then_some(()));
    let (window, [_, _, w, _]) = screen.shown()[0];
    screen.click(window, (w - 100, 300), 1, 0);
    screen.text("one\n");
    wait_server_text(&c, &b, "one");
    let new = call(&c, "block.split", json!({"block": a, "direction": "down", "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    e.wait(&c, "the new one", |p| p["panes"][&new]["sub"].is_u64().then_some(()));
    screen.text("two\n");
    wait_server_text(&c, &b, "two");
    call(&c, "block.close", json!({"block": new}));
    e.wait(&c, "gone", |p| (p["panes"].as_object()?.len() == 2).then_some(()));
    screen.text("three\n");
    wait_server_text(&c, &b, "three");
}

#[test]
fn gui_a_tab_dropped_on_another_window_comes_back() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let first = e.wait(&c, "first session", |p| p["tabs"][0]["window"].as_str().map(String::from));
    call(&c, "window.create", json!({"session": "s1", "command": ["cat"]}));
    e.wait(&c, "two tabs", |p| (p["shown_tabs"] == 2).then_some(()));
    assert_eq!(e.act(&c, "new-window", json!({})), 1);
    let end = Instant::now() + Duration::from_secs(10);
    while call(&c, "session.list", json!({})).as_array().unwrap().len() < 2 {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(50));
    }
    e.act(&c, "test-tab-to-other-window", json!({"window": first}));
    std::thread::sleep(Duration::from_millis(500));
    e.wait(&c, "the tab again", |p| (p["log"].as_array()?.iter().any(|l| l == "moving a tab") && p["shown_tabs"] == 2 && p["tabs"][0]["window"] == first.as_str()).then_some(()));
}

#[test]
fn gui_each_question_is_told_with_its_own_text() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let script = r#"while read -r x; do printf "\033]7501;$x\033\\"; done"#;
    let talker = |c: &Client| {
        let v = call(c, "session.create", json!({"command": ["sh", "-c", script]}));
        (v["session"].clone(), v["block"].as_str().unwrap().to_string())
    };
    let say = |c: &Client, b: &str, x: &str| call(c, "terminal.send_text", json!({"block": b, "text": format!("{x}\r")}));
    let (one, _) = talker(&c);
    let (two, b) = talker(&c);
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--session", one.as_str().unwrap()]);
    e.wait_app(&c);
    // What is there before the app is not news.
    e.wait(&c, "attached", |p| p["panes"].as_object()?.values().any(|v| v["sub"].is_u64()).then_some(()));
    let told = |b: &str, end: &str| {
        let (b, end) = (format!("{b}: "), end.to_string());
        move |p: &Value| p["notified"].as_array()?.iter().any(|n| n.as_str().unwrap().starts_with(&b) && n.as_str().unwrap().ends_with(&end)).then_some(())
    };
    let nothing = |p: &Value| (p["notified"] == json!([])).then_some(());
    // Seen, and asked once more with nothing in between.
    for _ in 0..2 {
        say(&c, &b, "state=blocked:kind=permission");
        e.wait(&c, "the question", told(&b, "needs your attention"));
        e.act(&c, "switch-session-to", json!({"session": two}));
        e.wait(&c, "seen", nothing);
        e.act(&c, "switch-session-to", json!({"session": one}));
        e.wait(&c, "back", |p| (p["session"] == one).then_some(()));
    }
    // Two helpers in one terminal: "Deploy?" and "Drop table?".
    say(&c, &b, "state=blocked:id=x/1:msg=RGVwbG95Pw==");
    e.wait(&c, "the first", told(&b, "| Deploy?"));
    say(&c, &b, "state=blocked:id=x/2:msg=RHJvcCB0YWJsZT8=");
    e.wait(&c, "the second", told(&b, "| Drop table?"));
    say(&c, &b, "state=clear");
    e.wait(&c, "answered", nothing);
    say(&c, &b, "state=done:id=x/1:msg=RGVwbG95Pw==");
    e.wait(&c, "one is done", told(&b, "is done | Deploy?"));
    say(&c, &b, "state=done:id=x/2:msg=RHJvcCB0YWJsZT8=");
    e.wait(&c, "so is the other", told(&b, "is done | Drop table?"));
    // Asked of a server that has just started, before the window is back.
    kill(e.daemon.as_mut().unwrap());
    e.start_daemon();
    let (c, _rx) = e.client();
    talker(&c);
    let (_, b) = talker(&c);
    say(&c, &b, "state=blocked:msg=RGVwbG95Pw==");
    e.wait_app(&c);
    e.wait(&c, "the question after the restart", |p| (p["notified"].as_array()?.len() == 1).then_some(()).and(told(&b, "| Deploy?")(p)));
}

/// Scripts and hooks repeat themselves; the user is called once.
#[test]
fn gui_the_same_thing_is_told_once() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    let script = r#"while read -r x; do printf "\033]7501;$x\033\\"; done"#;
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", script]}))["block"].as_str().unwrap().to_string();
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--session", "s1"]);
    e.wait_app(&c);
    e.wait(&c, "attached", |p| p["panes"].as_object()?.values().any(|v| v["sub"].is_u64()).then_some(()));
    let mut n = 0;
    let mut told = |what: &str, reports: &[&str], more: u64| {
        for r in reports {
            call(&c, "terminal.send_text", json!({"block": b, "text": format!("{r}\r")}));
            std::thread::sleep(Duration::from_millis(60));
        }
        std::thread::sleep(Duration::from_millis(300));
        n += more;
        assert_eq!(e.probe(&c)["notified_times"], n, "{what}");
    };
    told("said again", &["state=blocked:app=deploy"; 5], 1);
    told("with progress", &["state=blocked:app=deploy:progress=10", "state=blocked:app=deploy:progress=20"], 0);
    told("done, said again", &["state=clear", "state=done", "state=done"], 1);
    told("and done with the next task", &["state=working", "state=done"], 1);
    told("a message in between", &["state=clear", "state=blocked", "state=blocked"], 1);
    call(&c, "terminal.send_text", json!({"block": b, "text": "state=blocked\\033\\\\\\033]9;hello\r"}));
    std::thread::sleep(Duration::from_millis(200));
    told("and the question again", &["state=blocked"], 2);
    // An old error behind the questions of another helper is not news.
    let ask = ["state=blocked:id=x/2", "state=idle:id=x/2"];
    told("an error, and three questions", &[&["state=clear", "state=error:id=x/1"][..], &ask, &ask, &ask].concat(), 4);
    let two = ["state=blocked:id=x/1:app=a", "state=blocked:id=x/2:app=a"];
    told("two helpers with the same words", &[&["state=clear"][..], &two, &two, &two].concat(), 2);
    // One that ended meanwhile is.
    told("done behind a question", &["state=clear", "state=blocked:id=x/2", "state=done:id=x/1", "state=idle:id=x/2"], 2);
}

#[test]
fn gui_a_shell_has_the_rows_of_the_server_after_another_viewer_had_the_size() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let ids = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 100; printf '\\033[H\\033[J'; echo top; exec cat"]}));
    let b = ids["block"].as_str().unwrap().to_string();
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let size = e.wait(&c, "the app's size", |p| (p["panes"][&b]["owner"].is_string() && pane_text(p, &b).contains("top")).then(|| p["panes"][&b]["pty"].clone()));
    let other = call(&c, "window.create", json!({"session": ids["session"], "command": ["cat"]}))["block"].as_str().unwrap().to_string();
    let at = |e: &mut Env, b: &str| e.wait(&c, b, |p| (p["panes"][b]["sub"].is_u64() && p["panes"][b]["focused"] == true).then_some(()));
    e.act(&c, "next-tab", json!({}));
    at(&mut e, &other);
    // In sight, and in a tab that is not.
    for hidden in [false, true] {
        if !hidden {
            e.act(&c, "prev-tab", json!({}));
            at(&mut e, &b);
        }
        let sub = call(&c, "terminal.attach", json!({"block": b, "cols": 80, "rows": 20}))["sub"].clone();
        call(&c, "block.own", json!({"block": b, "mode": "take"}));
        for rows in [20, 16, 24] {
            call(&c, "terminal.resize", json!({"sub": sub, "cols": 80, "rows": rows}));
            e.wait(&c, "the other's size", |p| (p["panes"][&b]["pty"] == json!([80, rows])).then_some(()));
            std::thread::sleep(Duration::from_millis(200));
        }
        if hidden {
            // It goes, and the size comes back by itself.
            call(&c, "terminal.detach", json!({"sub": sub}));
            std::thread::sleep(Duration::from_millis(300));
            e.act(&c, "prev-tab", json!({}));
            at(&mut e, &b);
        }
        e.act(&c, "test-type", json!({"text": "x"}));
        e.wait(&c, "the app's size again", |p| (p["panes"][&b]["pty"] == size && p["panes"][&b]["note"] == "").then_some(()));
        std::thread::sleep(Duration::from_millis(500));
        assert_same_screen(&mut e, &c, &b);
        e.act(&c, "next-tab", json!({}));
        at(&mut e, &other);
    }
}

/// Whoever reads back is not disturbed by another viewer that comes and goes,
/// and has the server's rows from the next key on, also when the size is the
/// same as before.
#[test]
fn gui_reading_back_is_not_disturbed_by_another_viewer() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let b = call(&c, "session.create", json!({"command": ["sh", "-c", "seq 1 300; stty raw -echo; exec cat"]}))["block"].as_str().unwrap().to_string();
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control"]);
    e.wait_app(&c);
    let size = e.wait(&c, "the app's size", |p| (p["panes"][&b]["owner"].is_string() && pane_text(p, &b).contains("300")).then(|| p["panes"][&b]["pty"].clone()));
    let (cols, rows) = (size[0].as_u64().unwrap(), size[1].as_u64().unwrap());
    let (o, _rx2) = e.client();
    let sub = call(&o, "terminal.attach", json!({"block": b, "cols": 80, "rows": rows - 6}))["sub"].clone();
    call(&o, "block.own", json!({"block": b, "mode": "take"}));
    call(&o, "terminal.resize", json!({"sub": sub, "cols": 80, "rows": rows - 6}));
    e.wait(&c, "the other's size", |p| (p["panes"][&b]["pty"] == json!([80, rows - 6])).then_some(()));
    let w = screen.shown()[0].0;
    let p = e.probe(&c);
    screen.wheel(w, cell_at(&p, &b, 5, 5), true, 10);
    std::thread::sleep(Duration::from_millis(300));
    screen.drag(w, cell_at(&p, &b, 0, 1), cell_at(&p, &b, 3, 1), 1, 0);
    let seen = |p: &Value| (p["panes"][&b]["scroll"].clone(), p["panes"][&b]["selection"].clone(), p["panes"][&b]["sub"].clone());
    let before = e.wait(&c, "a selection", |p| p["panes"][&b]["selection"].as_str().is_some_and(|s| s.len() == 3).then(|| seen(p)));
    call(&o, "terminal.detach", json!({"sub": sub}));
    drop(o);
    e.wait(&c, "the app's size again", |p| (p["panes"][&b]["pty"] == size).then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(seen(&e.probe(&c)), before);
    // The other one as large as the app, which has the size without a change.
    let (o, _rx3) = e.client();
    let sub = call(&o, "terminal.attach", json!({"block": b, "cols": cols, "rows": rows}))["sub"].clone();
    screen.key('x' as u32, 0);
    e.wait(&c, "a fresh screen", |p| (p["panes"][&b]["sub"].is_u64() && p["panes"][&b]["sub"] != before.2).then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    assert_same_screen(&mut e, &c, &b);
    e.act(&c, "test-type", json!({"text": "\u{1b}[H\u{1b}[Jtop"}));
    e.wait(&c, "a cleared screen", |p| pane_text(p, &b).starts_with("top").then_some(()));
    std::thread::sleep(Duration::from_millis(500));
    assert_same_screen(&mut e, &c, &b);
    // With a key, with Take Size while reading back, and with an action that
    // types once the other has let go.
    for how in ["test-type", "take-size", "send-text"] {
        call(&o, "block.own", json!({"block": b, "mode": "take"}));
        for less in [9, if how == "test-type" { 0 } else { 5 }] {
            call(&o, "terminal.resize", json!({"sub": sub, "cols": cols, "rows": rows - less}));
            e.wait(&c, "the other's size", |p| (p["panes"][&b]["pty"][1] == rows - less).then_some(()));
            std::thread::sleep(Duration::from_millis(200));
        }
        if how == "take-size" {
            let p = e.probe(&c);
            screen.wheel(w, cell_at(&p, &b, 5, 5), true, 10);
            std::thread::sleep(Duration::from_millis(300));
        } else if how == "send-text" {
            call(&o, "terminal.detach", json!({"sub": sub}));
            call(&o, "block.own", json!({"block": b, "mode": "release"}));
            e.wait(&c, "the app's size", |p| (p["panes"][&b]["pty"] == size).then_some(()));
        }
        e.act(&c, how, json!({"text": "x"}));
        e.wait(&c, "the app's size", |p| (p["panes"][&b]["pty"] == size).then_some(()));
        std::thread::sleep(Duration::from_millis(700));
        assert_same_screen(&mut e, &c, &b);
    }
}

/// Random numbers that are the same for the same seed.
struct Dice(u64);

impl Dice {
    fn of(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn pick<T: Clone>(&mut self, all: &[T]) -> T {
        all[self.of(all.len())].clone()
    }
}

/// How many steps the random walks take, and from which seed: `WALK=7,400`.
fn walk(steps: usize) -> (u64, usize) {
    let given = std::env::var("WALK").unwrap_or_default();
    let mut parts = given.split(',').map(|p| p.parse::<u64>().ok());
    (parts.next().flatten().unwrap_or(1), parts.next().flatten().map_or(steps, |n| n as usize))
}

/// The rule: the pane the app says is in use is in sight and has the keyboard,
/// and what is typed after a key that goes to another pane is typed there,
/// whole, whatever the server and other clients do meanwhile.
#[test]
fn gui_the_keyboard_is_in_one_pane_whatever_happens() {
    let mut e = Env::new(Some(
        "hearth.bind('alt+n', 'new-tab') hearth.bind('alt+s', 'split-right') hearth.bind('alt+d', 'split-down') hearth.bind('alt+h', 'focus-left') hearth.bind('alt+l', 'focus-right') hearth.bind('alt+o', 'next-tab') hearth.bind('alt+p', 'prev-tab') hearth.bind('alt+z', 'zoom') hearth.bind('alt+m', 'new-session') hearth.bind('alt+r', 'rename-tab')",
    ));
    e.start_daemon();
    let (c, _rx) = e.client();
    call(&c, "session.create", json!({"command": ["cat"]}));
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host]);
    e.wait_app(&c);
    let (seed, steps) = walk(20);
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut did: Vec<String> = vec![];
    // Everything has come to rest: the view is the server's, and the rule holds.
    let rest = |e: &mut Env, did: &[String]| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let p = e.probe(&c);
            let here = p["focused"].as_str().unwrap_or("").to_string();
            let all = call(&c, "session.bootstrap", json!({"subscribe": false}));
            let theirs = all["sessions"].as_array().unwrap().iter().find(|s| s["id"] == p["session"]).map(|s| s["blocks"].as_object().unwrap().keys().cloned().collect::<HashSet<_>>());
            let ours = p["panes"].as_object().unwrap();
            let held: Vec<&String> = ours.iter().filter(|(_, v)| v["focused"] == true).map(|(b, _)| b).collect();
            let same = p["connected"] == true && theirs.is_some_and(|t| t == ours.keys().cloned().collect()) && ours.values().all(|v| v["sub"].is_u64() || v["mapped"] == false);
            if same && p["dialog"] == false && p["find"]["open"] == false && held == [&here] && ours[&here]["mapped"] == true && ours[&here]["sub"].is_u64() {
                return (p, here);
            }
            assert!(Instant::now() < deadline, "seed {seed}, after {did:#?}: in use {here}, keyboard in {held:?} ({}), same view {same}, dialog {}", p["keyboard"], p["dialog"]);
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // Also while the connection comes back.
    let show = |session: &Value| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while c.call("client.action", json!({"action": "switch-session-to", "args": {"session": session}})).is_err() {
            assert!(Instant::now() < deadline, "the app is not back");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    for step in 0..steps {
        let (p, here) = rest(&mut e, &did);
        let panes: Vec<String> = p["panes"].as_object().unwrap().keys().cloned().collect();
        let seen: Vec<String> = panes.iter().filter(|b| p["panes"][*b]["mapped"] == true).cloned().collect();
        let tabs = p["tabs"].as_array().unwrap().clone();
        let word = format!("q{step}x");
        let gap = dice.pick(&[0, 0, 15, 40, 90]);
        let any = dice.pick(&panes);
        let what = match dice.of(20) {
            // Few enough to be seen.
            _ if seen.len() > 5 => 10,
            _ if tabs.len() > 6 => 11,
            n => n,
        };
        let key = |k: char| screen.key(k as u32, ALT);
        let name = match what {
            0..=6 | 16 => {
                let keys = ["n", "s", "d", "h", "l", "o", "p"];
                let mut keys = keys[what % 7].to_string();
                if what == 16 || dice.of(3) == 0 {
                    keys.push(dice.pick(&['n', 's', 'h', 'l', 'o', 'p']));
                }
                keys.chars().for_each(key);
                format!("keys {keys}")
            }
            7 => {
                key('z');
                "zoom".into()
            }
            8 => {
                key('m');
                "new session".into()
            }
            9 => {
                let b = dice.pick(&seen);
                let at = |i: usize| p["panes"][&b]["at"][i].as_i64().unwrap() as i32 + 12;
                screen.click(screen.shown()[0].0, (at(0), at(1)), 1, 0);
                format!("click {b}")
            }
            10 => {
                let b = dice.pick(&seen);
                call(&c, "block.close", json!({"block": b}));
                format!("close {b}")
            }
            11 => {
                call(&c, "window.close", json!({"window": dice.pick(&tabs)["window"]}));
                "close a tab".into()
            }
            12 => {
                call(&c, "block.split", json!({"block": any, "direction": dice.pick(&["left", "up"]), "command": ["cat"]}));
                format!("another client splits {any}")
            }
            13 => {
                let _ = c.call("block.focus", json!({"block": any}));
                format!("another client goes to {any}")
            }
            14 => {
                call(&c, "block.zoom", json!({"block": any}));
                format!("another client zooms {any}")
            }
            15 => {
                link.cut();
                if dice.of(2) == 0 {
                    call(&c, "block.close", json!({"block": here}));
                }
                "lost connection".into()
            }
            17 => {
                screen.key('F' as u32, CTRL | SHIFT);
                screen.text("ab");
                std::thread::sleep(Duration::from_millis(200));
                if dice.of(2) == 0 {
                    call(&c, "block.split", json!({"block": any, "direction": "up", "command": ["cat"]}));
                    std::thread::sleep(Duration::from_millis(200));
                }
                screen.key(0xff1b, 0);
                "find".into()
            }
            18 => {
                key('r');
                e.wait(&c, "the dialog", |p| (p["dialog"] == true).then_some(()));
                if dice.of(2) == 0 {
                    call(&c, "block.close", json!({"block": here}));
                }
                std::thread::sleep(Duration::from_millis(300));
                screen.key(0xff1b, 0);
                "a dialog".into()
            }
            _ => {
                let all = call(&c, "session.list", json!({}));
                let to = dice.pick(all.as_array().unwrap())["id"].clone();
                show(&to);
                format!("session {to}")
            }
        };
        did.push(format!("{step}: {name}, {gap} ms"));
        // Closing the last one leaves an empty window.
        if call(&c, "session.list", json!({})).as_array().unwrap().is_empty() {
            let new = call(&c, "session.create", json!({"command": ["cat"]}))["session"].clone();
            show(&new);
            did.push("a new session".into());
        }
        // After a key, typed at once. What others do comes at no certain time.
        if !(matches!(what, 0..=8 | 16)) {
            rest(&mut e, &did);
        }
        for k in word.chars() {
            screen.key(k as u32, 0);
            std::thread::sleep(Duration::from_millis(gap));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, now) = rest(&mut e, &did);
            if server_text(&c, &now).contains(&word) {
                break;
            }
            let all = call(&c, "session.bootstrap", json!({"subscribe": false}));
            let texts = || all["sessions"].as_array().unwrap().iter().flat_map(|s| s["blocks"].as_object().unwrap().keys()).map(|b| (b.clone(), server_text(&c, b))).collect::<Vec<_>>();
            assert!(Instant::now() < deadline, "seed {seed}, after {did:#?}: {word} is not in {now}: {:?}", texts());
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// The rule: the desktop shows what a terminal said last and nobody has seen,
/// and that it needs the user only as long as it does. Whichever window hears
/// of it first, and also when nobody was there to hear.
#[test]
fn gui_notifications_are_what_nobody_has_seen_yet() {
    let mut e = Env::new(None);
    e.start_daemon();
    let (c, _rx) = e.client();
    let link = SlowLink::new(e.dir.join("link.sock"), e.sock());
    let host = format!("cmd:env HEARTH_SOCKET={} {} proxy", e.dir.join("link.sock").display(), bin("hearth").display());
    let script = "while read x; do case $x in m) printf '\\033]9;hello\\007';; q) exit;; *) printf \"\\033]7501;state=$x\\033\\\\\";; esac; done";
    let start = || {
        let ids = call(&c, "session.create", json!({"command": ["sh", "-c", script]}));
        (ids["block"].as_str().unwrap().to_string(), ids["session"].as_str().unwrap().to_string())
    };
    let mut live: Vec<(String, String)> = (0..4).map(|_| start()).collect();
    let _screen = Screen::new(e.display);
    e.start_app(&["--remote-control", "--host", &host, "--session", &live[0].1.clone()]);
    e.wait_app(&c);
    e.act(&c, "new-window", json!({}));
    let apps = || call(&c, "client.list", json!({})).as_array().unwrap().iter().filter(|x| x["kind"] == "app").map(|x| x["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let probe = e.dir.join("probe.json");
    // Every window's own state, once both are there and answer.
    let windows = |did: &[String]| -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut all = vec![];
            for a in apps() {
                let _ = c.call("client.action", json!({"client": a, "action": "probe", "args": {"nonce": a}}));
                let until = Instant::now() + Duration::from_millis(400);
                while Instant::now() < until {
                    if let Some(p) = std::fs::read(&probe).ok().and_then(|t| serde_json::from_slice::<Value>(&t).ok()).filter(|p| p["nonce"] == a.as_str() && p["client_id"] == a.as_str() && p["connected"] == true) {
                        all.push(p);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            if all.len() == 2 && apps().len() == 2 {
                return all;
            }
            assert!(Instant::now() < deadline, "after {did:#?}: {} windows answer", all.len());
        }
    };
    // What the user has before them.
    let seen = |all: &[Value]| -> HashSet<String> {
        all.iter().filter(|p| p["active"] == true).flat_map(|p| p["panes"].as_object().unwrap().iter().filter(|(_, v)| v["mapped"] == true).map(|(b, _)| b.clone()).collect::<Vec<_>>()).collect()
    };
    let (seed, steps) = walk(20);
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut did: Vec<String> = vec![];
    let mut states: HashMap<String, &str> = HashMap::new();
    let mut want: HashMap<String, &str> = HashMap::new();
    let pid = e.app.as_ref().unwrap().id() as i32;
    for step in 0..steps {
        let before = seen(&windows(&did));
        want.retain(|b, _| !before.contains(b));
        let (b, _) = dice.pick(&live);
        // Down, or busy, while it happens.
        let gone = dice.of(5) == 0;
        let busy = !gone && dice.of(4) == 0;
        if gone {
            link.cut();
        } else if busy {
            unsafe { libc::kill(pid, libc::SIGSTOP) };
        }
        let name = match dice.of(8) {
            0 if live.len() > 3 => {
                call(&c, "terminal.send_text", json!({"block": b, "text": "q\r"}));
                call(&c, "block.close", json!({"block": b}));
                live.retain(|(x, _)| *x != b);
                if want.get(&b) == Some(&"needs your attention") {
                    want.remove(&b);
                }
                format!("{b} ends")
            }
            1 => {
                live.push(start());
                "a new one".into()
            }
            2 | 3 if !gone && !busy => {
                let (_, to) = dice.pick(&live);
                let a = dice.pick(&apps());
                let _ = c.call("client.action", json!({"client": a, "action": "switch-session-to", "args": {"session": to}}));
                format!("{a} shows {to}")
            }
            _ => {
                let says: Vec<&str> = (0..1 + dice.of(3)).map(|_| dice.pick(&["blocked", "blocked", "working", "done", "m"])).collect();
                for x in &says {
                    if *x == "m" {
                        let heard = call(&c, "block.info", json!({"block": b}))["output_bytes"].as_u64();
                        call(&c, "terminal.send_text", json!({"block": b, "text": "m\r"}));
                        let end = Instant::now() + Duration::from_secs(5);
                        while call(&c, "block.info", json!({"block": b}))["output_bytes"].as_u64() <= heard.map(|n| n + 5) {
                            assert!(Instant::now() < end);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        if !gone && !before.contains(&b) {
                            want.insert(b.clone(), "| hello");
                        }
                    } else {
                        call(&c, "terminal.send_text", json!({"block": b, "text": format!("{x}\r")}));
                        let end = Instant::now() + Duration::from_secs(5);
                        while call(&c, "terminal.status", json!({"block": b}))["summary"] != *x {
                            assert!(Instant::now() < end);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        // Said again, it is asked again.
                        states.insert(b.clone(), x);
                        if !gone && !before.contains(&b) {
                            match *x {
                                "blocked" => _ = want.insert(b.clone(), "needs your attention"),
                                "done" => _ = want.insert(b.clone(), "is done"),
                                _ if want.get(&b) == Some(&"needs your attention") => _ = want.remove(&b),
                                _ => {}
                            }
                        }
                    }
                    // Told apart from the next one.
                    std::thread::sleep(Duration::from_millis(60));
                }
                // Only what it is now was there to be asked for.
                let now = states.get(&b).copied().unwrap_or("");
                if gone && says.iter().any(|x| *x != "m") {
                    match now {
                        "blocked" => _ = want.insert(b.clone(), "needs your attention"),
                        "done" => _ = want.insert(b.clone(), "is done"),
                        _ if want.get(&b) == Some(&"needs your attention") => _ = want.remove(&b),
                        _ => {}
                    }
                }
                format!("{b} says {says:?}")
            }
        };
        if busy {
            unsafe { libc::kill(pid, libc::SIGCONT) };
        }
        did.push(format!("{step}: {name}{}", if gone { ", connection lost" } else if busy { ", app busy" } else { "" }));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut held = 0;
        while held < 2 {
            let all = windows(&did);
            let sight = seen(&all);
            want.retain(|b, _| !sight.contains(b));
            let shown: HashMap<String, String> = all[0]["notified"].as_array().unwrap().iter().filter_map(|n| n.as_str()?.split_once(": ")).map(|(b, t)| (b.to_string(), t.to_string())).collect();
            let right = shown.len() == want.len() && want.iter().all(|(b, t)| shown.get(b).is_some_and(|s| s.ends_with(t)));
            held = if right { held + 1 } else { 0 };
            assert!(right || Instant::now() < deadline, "seed {seed}, after {did:#?}: shown {shown:?}, expected {want:?}, in sight {sight:?}");
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

/// Who has the keyboard after an action, in each state of the window: the
/// `same` pane, a `new` or an `other` one, the `find` bar, a dialog (`ask`),
/// or `none`. `gone`: the pane closes, and with it all there is. Left out (.)
/// where the state changes nothing for the action. Every action has a key here,
/// its own or one of the config below; not in it are a new window, the remote
/// control and those that need arguments.
///
/// States: one pane; several panes and tabs; one of them zoomed; no session;
/// the find bar open; scrolled up with everything selected; a full-screen
/// program; a program that has ended; a key mode; one that takes all keys; a
/// dialog open; the session menu open. There Ctrl+Shift+D is left out: it is
/// GTK's own, for its inspector.
const OWNERS: &str = "\
                 one   panes zoom  empty find  read  full  ended mode  only  ask   menu
new-tab          new   new   new   new   new   new   new   new   new   same  same  same
new-session      new   new   new   new   new   .     .     new   .     same  same  .
split-right      new   new   new   none  new   new   new   new   new   same  .     .
split-down       new   new   new   .     new   .     new   .     .     .     .     .
split-left       new   new   new   .     .     new   .     .     .     .     .     .
split-up         new   new   new   .     .     .     .     .     .     .     .     .
close-pane       ask   ask   ask   none  ask   .     ask   gone  .     same  same  .
close-tab        ask   ask   ask   none  ask   .     .     ask   .     .     .     same
zoom             same  same  same  none  same  same  same  same  same  same  same  same
balance          same  same  same  none  find  .     .     .     .     .     .     .
take-size        same  same  .     none  find  .     .     .     .     .     .     .
focus-left       same  same  same  none  find  .     .     .     .     .     .     .
focus-right      same  other other .     .     same  .     same  .     same  same  .
focus-up         same  same  .     .     .     .     .     .     .     .     .     .
focus-down       same  other other .     .     .     .     .     .     .     .     .
grow-left        same  same  .     none  find  .     .     .     .     .     .     .
grow-right       same  same  .     .     .     .     .     .     .     .     .     .
grow-up          same  same  .     .     .     .     .     .     .     .     .     .
grow-down        same  same  .     .     .     .     .     .     .     .     .     .
next-tab         same  other other none  .     same  .     same  .     same  same  .
prev-tab         same  same  same  .     .     .     .     .     .     .     .     .
rename-tab       ask   ask   .     none  ask   .     ask   ask   .     same  .     same
rename-session   ask   .     .     none  ask   .     .     .     .     .     .     .
switch-session   ask   .     .     ask   ask   .     .     .     .     .     .     .
paste            same  same  same  none  find  same  same  .     same  same  .     same
copy             same  .     .     none  find  same  .     .     .     .     .     .
select-all       same  .     .     none  find  same  same  .     .     .     .     .
find             find  find  find  none  find  find  find  find  find  same  same  same
font-bigger      same  same  same  none  find  same  same  .     .     same  .     .
font-smaller     same  .     .     .     .     .     same  .     .     .     .     .
font-reset       same  .     .     .     find  .     .     .     .     .     .     .
reload-config    same  .     .     none  find  same  .     .     same  .     .     .
reconnect        same  .     same  none  find  .     .     same  .     .     .     .
exit-mode        same  .     .     none  find  .     .     .     same  same  .     .
command-palette  ask   ask   .     ask   ask   ask   ask   ask   ask   same  same  same";

/// The keys of the table: the default ones, and the config's for the rest.
const TABLE_KEYS: &[(&str, u32, i32)] = &[
    ("new-tab", 'T' as u32, CTRL | SHIFT), ("close-pane", 'W' as u32, CTRL | SHIFT), ("split-right", 'D' as u32, CTRL | SHIFT), ("split-down", 'E' as u32, CTRL | SHIFT),
    ("command-palette", 'P' as u32, CTRL | SHIFT), ("switch-session", 'S' as u32, CTRL | SHIFT), ("copy", 'C' as u32, CTRL | SHIFT), ("paste", 'V' as u32, CTRL | SHIFT),
    ("find", 'F' as u32, CTRL | SHIFT), ("zoom", 'Z' as u32, CTRL | SHIFT), ("next-tab", 0xff56, CTRL), ("prev-tab", 0xff55, CTRL), ("focus-left", 0xff51, ALT), ("focus-right", 0xff53, ALT),
    ("focus-up", 0xff52, ALT), ("focus-down", 0xff54, ALT), ("font-bigger", '+' as u32, CTRL | SHIFT), ("font-smaller", '-' as u32, CTRL), ("font-reset", '0' as u32, CTRL),
    ("new-session", 'a' as u32, ALT), ("split-left", 'b' as u32, ALT), ("split-up", 'c' as u32, ALT), ("close-tab", 'd' as u32, ALT), ("balance", 'e' as u32, ALT), ("take-size", 'f' as u32, ALT),
    ("grow-left", 'g' as u32, ALT), ("grow-right", 'h' as u32, ALT), ("grow-up", 'i' as u32, ALT), ("grow-down", 'j' as u32, ALT), ("rename-tab", 'k' as u32, ALT), ("rename-session", 'l' as u32, ALT),
    ("select-all", 'm' as u32, ALT), ("reload-config", 'n' as u32, ALT), ("reconnect", 'o' as u32, ALT), ("exit-mode", 'p' as u32, ALT),
];

struct Table {
    e: Env,
    c: Client,
    screen: Screen,
    marks: u32,
    wrong: Vec<String>,
}

impl Table {
    fn new() -> Table {
        let mut config = "hearth.mode{ name = 'mode', bindings = { Z = 'zoom' } } hearth.mode{ name = 'only', exclusive = true, bindings = { Z = 'zoom' } }".to_string();
        for (a, k, _) in TABLE_KEYS.iter().filter(|(_, _, m)| *m == ALT) {
            if let Some(k) = char::from_u32(*k).filter(char::is_ascii_lowercase) {
                config += &format!(" hearth.bind('alt+{k}', '{a}')");
            }
        }
        let mut e = Env::new(Some(&config));
        // Also the shell of a new pane: one that draws its prompt late repeats
        // what was typed before.
        for f in [".bashrc", ".bash_profile"] {
            std::fs::write(e.dir.join("home").join(f), "exec cat").unwrap();
        }
        e.start_daemon();
        let (c, _) = e.client();
        call(&c, "session.create", json!({"command": ["sh", "-c", "printf clip; exec cat"]}));
        let screen = Screen::new(e.display);
        e.start_app(&["--remote-control"]);
        e.wait_app(&c);
        let mut t = Table { e, c, screen, marks: 0, wrong: vec![] };
        // Something to paste.
        t.e.wait(&t.c, "the first pane", |p| p["panes"].as_object()?.values().any(|v| v["focused"] == true && v["text"].as_str().is_some_and(|t| t.contains("clip"))).then_some(()));
        t.press("select-all");
        t.press("copy");
        let (copied, p) = t.until(5000, |t, p| {
            t.e.act(&t.c, "test-clipboard", json!({}));
            p["log"].as_array().unwrap().iter().any(|l| l.as_str().unwrap().trim_end() == "clipboard=clip")
        });
        assert!(copied, "{}", p["log"]);
        t
    }

    fn press(&self, action: &str) {
        let (_, key, mods) = TABLE_KEYS.iter().find(|(a, ..)| *a == action).unwrap();
        self.screen.key(*key, *mods);
    }

    /// Waits up to `ms` for something in the app's state; the state it had last.
    fn until(&mut self, ms: u64, f: impl Fn(&Table, &Value) -> bool) -> (bool, Value) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let p = self.e.probe(&self.c);
            let good = f(self, &p);
            if good || Instant::now() > deadline {
                return (good, p);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// A session of its own in the state asked for; the others end.
    fn bring_about(&mut self, state: &str) -> Value {
        let program = match state {
            "read" => "seq 1 200; exec cat",
            "full" => r"printf '\033[?1049h\033[2J\033[H'; exec cat",
            "ended" => "exit 3",
            _ => "exec cat",
        };
        let new = call(&self.c, "session.create", json!({"command": ["sh", "-c", program]}));
        let (sid, b) = (new["session"].clone(), new["block"].as_str().unwrap().to_string());
        let several = state == "panes" || state == "zoom";
        if several {
            for dir in ["right", "down"] {
                call(&self.c, "block.split", json!({"block": b, "direction": dir, "command": ["cat"]}));
            }
            call(&self.c, "window.create", json!({"session": sid, "command": ["cat"]}));
            call(&self.c, "block.focus", json!({"block": b}));
            if state == "zoom" {
                call(&self.c, "block.zoom", json!({"block": b}));
            }
        }
        self.e.act(&self.c, "exit-mode", json!({}));
        self.e.act(&self.c, "font-reset", json!({}));
        self.e.act(&self.c, "switch-session-to", json!({"session": sid}));
        for s in view(&self.c).as_array().unwrap().iter().filter(|s| s["id"] != sid) {
            call(&self.c, "session.close", json!({"session": s["id"]}));
        }
        let seen = if state == "panes" { 3 } else { 1 };
        let ready = |_: &Table, p: &Value| p["session"] == sid && p["focused"] == b.as_str() && p["panes"][&b]["focused"] == true && p["tabs"].as_array().unwrap().len() == 1 + several as usize
            && p["panes"].as_object().unwrap().values().filter(|v| v["mapped"] == true && v["sub"].is_u64()).count() == seen
            && p["panes"].as_object().unwrap().values().filter(|v| v["mapped"] == true).all(|v| v["pty"] == json!([v["cols"], v["rows"]]))
            && match state { "read" => pane_text(p, &b).contains("200"), "ended" => p["panes"][&b]["note"] == "exited with code 3", _ => true };
        let (good, p) = self.until(8000, ready);
        assert!(good, "{state} is not there: {p}");
        match state {
            "empty" => {
                call(&self.c, "session.close", json!({"session": sid}));
            }
            "find" => self.screen.key('F' as u32, CTRL | SHIFT),
            "read" => {
                self.press("select-all");
                self.e.act(&self.c, "test-scroll", json!({"by": -50}));
            }
            "ask" => self.press("rename-tab"),
            "menu" => {
                self.e.act(&self.c, "test-session-menu", json!({}));
            }
            "mode" | "only" => {
                self.e.act(&self.c, "enter-mode", json!({"mode": state}));
            }
            _ => {}
        }
        let end = p["panes"][&b]["scroll"].clone();
        let (good, p) = self.until(5000, |_, p| match state {
            "empty" => p["stack"] == "empty",
            "find" => p["find"]["focused"] == true,
            "read" => p["panes"][&b]["selected"] == true && p["panes"][&b]["scroll"] != end,
            "mode" | "only" => p["mode"] == state,
            "ask" => p["dialog"] == true && p["keyboard"] == "GtkText",
            // Not the rows of the time before, which it opens with.
            "menu" => p["keyboard"].as_str().is_some_and(|k| k == format!("session:{}", sid.as_str().unwrap())),
            _ => true,
        });
        assert!(good, "{state} is not there: {p}");
        p
    }

    /// Whether the action did what docs/CONFIG.md says of it.
    fn effect(&self, action: &str, state: &str, was: &Value, p: &Value) -> bool {
        let b = was["focused"].as_str().unwrap_or("");
        let now = p["focused"].as_str().unwrap_or("");
        let (old, new) = (&was["panes"][b], &p["panes"][b]);
        let count = |p: &Value, k: &str| p[k].as_array().map_or(0, |a| a.len()) as i64;
        let seen = |p: &Value| p["panes"].as_object().unwrap().values().filter(|v| v["mapped"] == true).count();
        let at = |id: &str, i: usize| p["panes"][id]["at"][i].as_i64().unwrap_or(-1);
        let divider = |p: &Value, i: usize| p["tabs"][0]["dividers"].as_array().and_then(|d| d.iter().find(|d| d["path"] == ["", "a"][i])).map_or(0, |d| d["position"].as_i64().unwrap());
        let tab = |p: &Value| p["tabs"].as_array().unwrap().iter().position(|t| t["selected"] == true);
        let scale = |v: &Value| v["font_scale"].as_f64().unwrap_or(1.0);
        let several = state == "panes" || state == "zoom";
        if state == "ask" || state == "menu" {
            return (count(was, "tabs"), seen(was), &was["session"], &was["keyboard"]) == (count(p, "tabs"), seen(p), &p["session"], &p["keyboard"]) && p["find"]["open"] == false && p["palette"].is_null();
        }
        if state == "only" || state == "empty" && !["new-tab", "new-session", "switch-session", "command-palette"].contains(&action) {
            return (count(was, "tabs"), seen(was), tab(was), scale(old)) == (count(p, "tabs"), seen(p), tab(p), scale(new)) && p["find"]["open"] == false && (state == "empty" || p["mode"] == "only");
        }
        match action {
            "new-tab" if state != "empty" => count(p, "tabs") == count(was, "tabs") + 1 && tab(p) != tab(was),
            "new-tab" | "new-session" => p["session"] != was["session"] && count(p, "tabs") == 1,
            "split-right" => at(now, 0) > at(b, 0) && at(now, 1) == at(b, 1),
            "split-left" => at(now, 0) < at(b, 0) && at(now, 1) == at(b, 1),
            "split-down" => at(now, 1) > at(b, 1) && at(now, 0) == at(b, 0),
            "split-up" => at(now, 1) < at(b, 1) && at(now, 0) == at(b, 0),
            "zoom" => seen(p) == if state == "panes" { 1 } else if state == "zoom" { 3 } else { 1 },
            "balance" if state == "panes" => divider(p, 0) > divider(was, 0) + 20,
            "focus-right" if several => at(now, 0) > at(b, 0),
            "focus-down" if several => at(now, 1) > at(b, 1),
            "grow-left" if several => divider(p, 0) < divider(was, 0),
            "grow-right" if several => divider(p, 0) > divider(was, 0),
            "grow-up" if several => divider(p, 1) < divider(was, 1),
            "grow-down" if several => divider(p, 1) > divider(was, 1),
            "next-tab" if several => tab(p) == Some(1),
            "paste" if state == "find" => p["find"]["text"].as_str().unwrap().contains("clip"),
            "paste" => server_text(&self.c, b).contains("clip"),
            "copy" if state == "read" => new["selected"] == true,
            "select-all" if state != "find" => new["selected"] == true,
            "find" => p["find"]["open"] == true,
            "font-bigger" => scale(new) > scale(old),
            "font-smaller" => scale(new) < scale(old),
            "font-reset" => scale(new) == 1.0,
            "reload-config" => p["log"].as_array().unwrap().last().is_some_and(|l| l == "Configuration reloaded"),
            "reconnect" => p["connected"] == true && p["banner"].is_null() && (b.is_empty() || new["sub"].is_u64()) && p["client_id"] != was["client_id"],
            "exit-mode" => p["mode"].is_null(),
            "command-palette" | "switch-session" => p["palette"].is_array(),
            _ => true,
        }
    }

    /// What the app shows is what the server has; what is not, in words.
    fn differs(&self, p: &Value) -> Option<String> {
        let ours = p["session"].as_str().unwrap_or("");
        let all = view(&self.c);
        if p["stack"] == "empty" {
            return (!all.as_array().unwrap().is_empty()).then(|| "no session shown, but there is one".into());
        }
        let v = self.c.call("session.view", json!({"session": ours})).ok()?;
        let ids = |v: &Value, k: &str| v.as_array().unwrap().iter().map(|w| w[k].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
        if ids(&v["windows"], "id") != ids(&p["tabs"], "window") {
            return Some(format!("tabs {:?}, the server has {:?}", ids(&p["tabs"], "window"), ids(&v["windows"], "id")));
        }
        let shown = p["tabs"].as_array().unwrap().iter().position(|t| t["selected"] == true)?;
        let w = &v["windows"][shown];
        let mut want = vec![];
        match w["zoom"].as_str() {
            Some(z) => want.push(z.to_string()),
            None => leaves(&w["layout"], &mut want),
        }
        want.sort();
        let panes = p["panes"].as_object().unwrap();
        let mut seen: Vec<String> = panes.iter().filter(|(_, v)| v["mapped"] == true).map(|(b, _)| b.clone()).collect();
        seen.sort();
        if seen != want || w["focus"] != p["focused"] {
            return Some(format!("shows {seen:?} and uses {}, the server has {want:?} and {}", p["focused"], w["focus"]));
        }
        seen.iter().find_map(|b| {
            let v = &panes[b];
            let size = json!([v["cols"], v["rows"]]);
            let (app, server) = (pane_text(p, b), server_text(&self.c, b));
            if v["pty"] != size {
                Some(format!("{b} is {size} and its terminal {}", v["pty"]))
            } else {
                (v["scroll"].as_f64() == Some(0.0) && app != server).then(|| format!("{b} shows {app:?}, the server has {server:?}"))
            }
        })
    }

    /// Types a word: it has to be where the owner says, once, and nowhere else.
    fn marker(&mut self, owner: &str, was: &Value) -> Result<(), String> {
        self.marks += 1;
        let word = format!("q{}x", self.marks);
        self.screen.text(&word);
        let old = was["focused"].as_str().unwrap_or("").to_string();
        let ended = was["panes"][&old]["note"].as_str().is_some_and(|n| n.starts_with("exited"));
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let p = self.e.probe(&self.c);
            let here = p["focused"].as_str().unwrap_or("").to_string();
            let all = call(&self.c, "session.bootstrap", json!({"subscribe": false}));
            let mut got = vec![];
            for b in all["sessions"].as_array().unwrap().iter().flat_map(|s| s["blocks"].as_object().unwrap().keys()) {
                got.extend(server_text(&self.c, b).matches(&word).map(|_| b.clone()));
            }
            if p["find"]["text"].as_str().is_some_and(|t| t.contains(&word)) {
                got.push("find".into());
            }
            let is = p["keyboard"] == "VteTerminal" && p["panes"][&here]["focused"] == true;
            let good = match owner {
                "same" => is && here == old && (got == [here.clone()] || ended && got.is_empty()),
                "new" => is && was["panes"].get(&here).is_none() && got == [here.clone()],
                "other" => is && here != old && was["panes"].get(&here).is_some() && got == [here.clone()],
                "find" => p["find"]["focused"] == true && got == ["find"],
                _ => got.is_empty() && p["stack"] == "empty",
            };
            let differs = self.differs(&p);
            if good && differs.is_none() {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(match differs {
                    Some(d) if good => d,
                    _ => format!("'{word}' is in {got:?}; in use was {old}, is {here}, the keyboard is on {}, find bar {}", p["keyboard"], p["find"]),
                });
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn cell(&mut self, action: &str, state: &str, owner: &str) -> Result<(), String> {
        let was = self.bring_about(state);
        self.press(action);
        let asks = owner == "ask";
        let (good, p) = self.until(4000, |t, p| p["dialog"] == (asks || state == "ask") && (owner == "gone") == (p["stack"] == "empty" && state != "empty") && t.effect(action, state, &was, p));
        if !good {
            return Err(format!("no effect: dialog {}, page {}, {} tabs, find bar {}, mode {}, connected {}, banner {}, log {}", p["dialog"], p["stack"], p["tabs"].as_array().unwrap().len(), p["find"], p["mode"], p["connected"], p["banner"], p["log"]));
        }
        if asks || state == "ask" || state == "menu" {
            // For the dialog, not for what is behind it.
            self.screen.text("q");
            self.screen.key(0xff1b, 0);
            if !self.until(4000, |_, p| p["dialog"] == false && !p["keyboard"].as_str().unwrap_or("").starts_with("session:")).0 {
                return Err("Escape does not close the dialog".into());
            }
        }
        let owner = match (owner, state) {
            ("ask", "find") => "find",
            ("ask", "empty") | ("gone", _) => "none",
            ("ask", _) => "same",
            (o, _) => o,
        };
        if state == "only" {
            // It takes letters too.
            self.e.act(&self.c, "exit-mode", json!({}));
            self.until(3000, |_, p| p["mode"].is_null());
        }
        self.marker(owner, &was)?;
        if owner == "none" {
            // The page has one button.
            self.screen.key(0xff0d, 0);
            if !self.until(3000, |_, p| p["stack"] == "tabs" && p["panes"].as_object().unwrap().values().any(|v| v["focused"] == true)).0 {
                return Err("Enter does not start a session".into());
            }
        }
        if owner == "find" {
            // Escape leaves a mode first.
            self.e.act(&self.c, "exit-mode", json!({}));
            self.until(3000, |_, p| p["mode"].is_null());
            self.screen.key(0xff1b, 0);
            if !self.until(3000, |_, p| p["find"]["open"] == false && p["keyboard"] == "VteTerminal").0 {
                return Err("Escape does not close the find bar".into());
            }
        } else if state == "find" {
            self.e.act(&self.c, "test-find", json!({"signal": "stop-search"}));
        }
        Ok(())
    }

    /// The columns asked for, or `TABLE=action,state`.
    fn run(states: &[&str]) {
        let only = std::env::var("TABLE").unwrap_or_default();
        let mut only = only.split(',').map(String::from).chain([String::new(), String::new()]);
        let (action, state) = (only.next().unwrap(), only.next().unwrap());
        let mut t = Table::new();
        let mut rows = OWNERS.lines().map(|l| l.split_whitespace().collect::<Vec<_>>());
        let head = rows.next().unwrap();
        for row in rows.filter(|r| action.is_empty() || r[0] == action) {
            for (s, owner) in head.iter().zip(&row[1..]).filter(|(s, o)| states.contains(s) && **o != "." && (state.is_empty() || **s == state)) {
                if let Err(e) = t.cell(row[0], s, owner) {
                    t.wrong.push(format!("{} with {s}: {e}", row[0]));
                    // Whatever is open would be in the way of the next.
                    t.screen.key(0xff1b, 0);
                    t.e.act(&t.c, "test-close-dialog", json!({}));
                    t.e.act(&t.c, "test-find", json!({"signal": "stop-search"}));
                    t.until(1000, |_, p| p["dialog"] == false && p["find"]["open"] == false);
                }
            }
        }
        assert!(t.wrong.is_empty(), "{} wrong:\n{}", t.wrong.len(), t.wrong.join("\n"));
        let log = t.e.app_log();
        assert!(!log.contains("CRITICAL") && !log.contains("panicked"), "{log}");
    }
}

#[test]
fn gui_every_action_leaves_the_keyboard_where_it_belongs() {
    Table::run(&["one", "empty"]);
}

#[test]
fn gui_every_action_with_several_panes_leaves_the_keyboard_where_it_belongs() {
    Table::run(&["panes", "zoom"]);
}

#[test]
fn gui_every_action_with_a_find_bar_a_dialog_or_a_menu_leaves_the_keyboard_where_it_belongs() {
    Table::run(&["find", "ask", "menu"]);
}

#[test]
fn gui_every_action_over_a_program_or_in_a_mode_leaves_the_keyboard_where_it_belongs() {
    Table::run(&["read", "full", "ended", "mode", "only"]);
}
