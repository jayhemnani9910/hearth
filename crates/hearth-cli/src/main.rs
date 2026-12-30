//! hearth: command-line control of a Hearth server. Works without the GUI.
//! stdout carries results (JSON with --json); diagnostics go to stderr.

/// println!, but a reader that left (`hearth api list | head`) or a full disk
/// ends the command instead of panicking.
macro_rules! outln {
    ($($a:tt)*) => { $crate::put(format_args!("{}\n", format_args!($($a)*))) };
}
macro_rules! out {
    ($($a:tt)*) => { $crate::put(format_args!($($a)*)) };
}

mod agent;
mod attach;
mod script;

use hearth_core::conn::{self, ApiError, Client, ConnectError, Incoming, Target};
use hearth_core::proto::code;
use serde_json::{Value, json};
use std::io::Write;
use std::process::exit;
use std::time::{Duration, Instant};

const HELP: &str = "\
hearth - control a Hearth terminal server

usage: hearth [--host ADDR] [--json] <command> [args]

sessions and layout
  ls                                   list sessions, windows and terminals
  new [-n NAME] [-c DIR] [-- CMD...]   new session
  tab [-t SESSION] [-n NAME] [-c DIR] [-- CMD...]
  split [-t BLOCK] [-d right|down|left|up] [-c DIR] [-- CMD...]
  rename session|window ID NAME
  kill [-t BLOCK]                      terminate a terminal's process group
  close-window WINDOW | close-session SESSION
  focus [-t BLOCK] [-d DIR] | zoom [-t BLOCK] | balance -w WINDOW
  resize [-t BLOCK] -d DIR [--amount F] | swap A B | move BLOCK --to TARGET -d DIR
  move-window WINDOW INDEX | select-window WINDOW
                                       (focus and select-window do not move
                                       windows that are open)
terminals
  run [-p window|session|right|down|left|up] [-t TARGET] [--shell none|login|interactive]
      [-c DIR] [--close] [--wait] -- CMD...
  send [-t BLOCK] [--paste] TEXT...     write text
  keys [-t BLOCK] KEY...               Enter C-c M-x Up F5 ...
  capture [-t BLOCK] [--format text|html|vt] [--history] [--join]
  wait [-t BLOCK] [--timeout MS] [--text TEXT]   exit status = the program's
  info [-t BLOCK] | status [-t BLOCK] | size -t BLOCK COLS ROWS
  attach [-t BLOCK] [--detach KEY]     view a terminal here (Ctrl-] detaches,
                                       or KEY: ctrl-a, ..., none)
automation
  events                               stream server events (JSON lines)
  api list | api describe METHOD | api call METHOD [JSON]
  action list | action run NAME [key=value...]
  config show | config reload
  lua FILE [ARGS...]                   run a Lua script against the server
  agent setup|remove [--agent claude|codex|all] [--dry-run] | agent context
server
  server status | server stop [--force] | server start
  proxy [--no-start]                   bridge stdio to the local server (for ssh)
  version

Targets default to $HEARTH_BLOCK / $HEARTH_SESSION when run inside Hearth, not with
--host.
Exit codes: 0 ok, 1 failed, 2 usage, 3 not found, 4 ambiguous, 5 timeout,
6 rejected, 7 no server or connection lost.";

pub struct Args {
    pub json: bool,
    pub host: Option<String>,
    rest: Vec<String>,
}

pub fn die(code_: i32, msg: impl std::fmt::Display) -> ! {
    eprintln!("hearth: {}", plain(&msg.to_string(), true));
    exit(code_)
}

/// Text from elsewhere (names, folders, messages) without control characters,
/// which the terminal would act on. `lines`: may have several lines.
fn plain(s: &str, lines: bool) -> String {
    s.chars().map(|c| if c.is_control() && !(lines && matches!(c, '\n' | '\t')) { '\u{fffd}' } else { c }).collect()
}

pub fn put(text: std::fmt::Arguments) {
    let mut o = std::io::stdout().lock();
    if let Err(e) = o.write_fmt(text).and_then(|()| o.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            // As other tools end: 128 + SIGPIPE.
            exit(141);
        }
        die(1, format!("cannot write the output: {e}"));
    }
}

pub fn exit_code(e: &ApiError) -> i32 {
    match e.code.as_str() {
        code::INVALID | code::UNKNOWN_METHOD => 2,
        code::NOT_FOUND => 3,
        code::AMBIGUOUS => 4,
        code::TIMEOUT => 5,
        code::DENIED => 6,
        "disconnected" => 7,
        _ => 1,
    }
}

fn target(host: &Option<String>) -> Target {
    match host.as_deref().or(std::env::var("HEARTH_HOST").ok().as_deref()) {
        Some(h) => Target::parse(h).unwrap_or_else(|e| die(2, e)),
        None => Target::Unix(hearth_core::paths::socket_path()),
    }
}

/// Terminal ids mean nothing on another server: b1 exists on each of them. The
/// terminal this is typed in is a default only on its own.
fn forget_own_terminal_elsewhere(host: &Option<String>) {
    let own = std::env::var_os("HEARTH_SERVER").map(std::path::PathBuf::from);
    if own.is_some_and(|own| !matches!(target(host), Target::Unix(p) if p == own)) {
        // Safe: no other thread runs yet.
        unsafe {
            std::env::remove_var("HEARTH_BLOCK");
            std::env::remove_var("HEARTH_SESSION");
        }
    }
}

pub fn connect(host: &Option<String>, kind: &str) -> (Client, std::sync::mpsc::Receiver<conn::Incoming>) {
    let target = target(host);
    let local_default = matches!(&target, Target::Unix(p) if *p == hearth_core::paths::socket_path());
    match Client::connect(&target, kind, "hearth-cli") {
        Ok(c) => c,
        Err(ConnectError::NoServer(_)) if local_default => {
            if let Err(e) = conn::ensure_local_server() {
                die(7, e);
            }
            Client::connect(&target, kind, "hearth-cli").unwrap_or_else(|e| die(7, e))
        }
        Err(e @ ConnectError::Rejected(_)) => die(6, e),
        Err(e) => die(7, e),
    }
}

/// Simple flag parser: `flag(&["-t", "--target"])` takes a value.
pub struct Flags {
    v: Vec<String>,
    pub tail: Vec<String>,
}

impl Flags {
    pub fn new(args: &[String]) -> Flags {
        let (v, tail) = match args.iter().position(|a| a == "--") {
            Some(i) => (args[..i].to_vec(), args[i + 1..].to_vec()),
            None => (args.to_vec(), vec![]),
        };
        Flags { v, tail }
    }
    pub fn opt(&mut self, names: &[&str]) -> Option<String> {
        let i = self.v.iter().position(|a| names.contains(&a.as_str()))?;
        if i + 1 >= self.v.len() {
            die(2, format!("{} needs a value", names[0]));
        }
        let val = self.v.remove(i + 1);
        self.v.remove(i);
        Some(val)
    }
    pub fn has(&mut self, names: &[&str]) -> bool {
        match self.v.iter().position(|a| names.contains(&a.as_str())) {
            Some(i) => {
                self.v.remove(i);
                true
            }
            None => false,
        }
    }
    pub fn positional(&mut self) -> Vec<String> {
        if let Some(bad) = self.v.iter().find(|a| a.starts_with('-') && a.len() > 1 && a.parse::<f64>().is_err()) {
            die(2, format!("unknown option {bad}"));
        }
        let mut pos = std::mem::take(&mut self.v);
        // After `--` nothing is an option, but it is an argument as before it.
        pos.append(&mut self.tail);
        pos
    }
    /// The positional arguments, at most `n`. One too many is refused, not
    /// ignored: `hearth kill b5` must not end the terminal it is typed in.
    pub fn at_most(&mut self, n: usize) -> Vec<String> {
        let pos = self.positional();
        if let Some(extra) = pos.get(n) {
            let hint = if n == 0 && extra.starts_with('b') { "; a terminal is given with -t" } else { "" };
            die(2, format!("unexpected argument '{extra}'{hint}"));
        }
        pos
    }
}

fn block_target(f: &mut Flags) -> String {
    f.opt(&["-t", "--target"])
        .or_else(|| std::env::var("HEARTH_BLOCK").ok())
        .unwrap_or_else(|| die(2, "no target terminal: pass -t BLOCK or run inside a Hearth terminal"))
}

fn session_target(f: &mut Flags) -> String {
    f.opt(&["-t", "--target"])
        .or_else(|| std::env::var("HEARTH_SESSION").ok())
        .unwrap_or_else(|| die(2, "no target session: pass -t SESSION or run inside a Hearth terminal"))
}

fn spawn_params(args: &Args, f: &mut Flags, p: &mut Value) {
    let local = matches!(target(&args.host), Target::Unix(_));
    if local {
        p["env"] = hearth_core::paths::session_env();
    }
    match f.opt(&["-c", "--cwd"]) {
        Some(c) if local => {
            let abs = std::fs::canonicalize(&c).unwrap_or_else(|e| die(2, format!("{c}: {e}")));
            if !abs.is_dir() {
                die(2, format!("{c}: not a directory"));
            }
            p["cwd"] = json!(abs.display().to_string());
        }
        Some(c) if c.starts_with('/') => p["cwd"] = json!(c),
        Some(c) => die(2, format!("-c {c}: a directory on another host is given in full, from /")),
        // A command belongs to the directory it is typed in (`hearth run -- make`).
        None if local && !f.tail.is_empty() => {
            let d = std::env::current_dir().unwrap_or_else(|e| die(1, format!("the directory this is typed in: {e}; give one with -c")));
            p["cwd"] = json!(d.display().to_string());
        }
        None => {}
    }
    if let Some(s) = f.opt(&["--shell"]) {
        p["shell"] = json!(s);
    }
    if !f.tail.is_empty() {
        p["command"] = json!(std::mem::take(&mut f.tail));
    }
}

fn print(args: &Args, v: &Value, human: impl FnOnce(&Value)) {
    if args.json {
        outln!("{}", serde_json::to_string_pretty(v).unwrap());
    } else {
        human(v)
    }
}

fn call(c: &Client, method: &str, p: Value) -> Value {
    c.call(method, p).unwrap_or_else(|e| die(exit_code(&e), e))
}

/// The terminals in a layout.
fn leaves(n: &Value, out: &mut Vec<String>) {
    if let Some(b) = n["block"].as_str() {
        out.push(b.to_string());
    } else if n.is_object() {
        leaves(&n["a"], out);
        leaves(&n["b"], out);
    }
}

/// Until the programs of closed terminals are gone, so the next command finds
/// their ports and files free. The server kills what ignores a hangup.
fn wait_ended(c: &Client, blocks: &[String]) {
    for b in blocks {
        let _ = c.call_timeout("terminal.wait", json!({"block": b, "timeout_ms": 4000}), Duration::from_secs(5));
    }
}

fn print_ids(v: &Value) {
    let parts: Vec<String> = ["session", "window", "block"]
        .iter()
        .filter_map(|k| v[*k].as_str().map(|s| format!("{k}={s}")))
        .collect();
    outln!("{}", parts.join(" "));
}

fn ls(args: &Args, c: &Client) {
    let v = call(c, "session.bootstrap", json!({"subscribe": false}));
    if args.json {
        outln!("{}", serde_json::to_string_pretty(&v["sessions"]).unwrap());
        return;
    }
    let sessions = v["sessions"].as_array().cloned().unwrap_or_default();
    if sessions.is_empty() {
        outln!("no sessions");
    }
    for s in sessions {
        outln!("{} {}", s["id"].as_str().unwrap_or(""), plain(s["name"].as_str().unwrap_or(""), false));
        for w in s["windows"].as_array().into_iter().flatten() {
            let active = if w["id"] == s["active_window"] { "*" } else { " " };
            outln!("  {active}{} {}", w["id"].as_str().unwrap_or(""), plain(w["name"].as_str().unwrap_or(""), false));
            let mut leaves = vec![];
            collect_leaves(&w["layout"], &mut leaves);
            for b in leaves {
                let info = &s["blocks"][&b];
                let focus = if w["focus"] == b.as_str() { ">" } else { " " };
                let name = info["process"]["name"].as_str().unwrap_or("?");
                let cwd = info["cwd"]["reported"].as_str().or(info["cwd"]["process"].as_str()).unwrap_or("");
                let st = info["status_summary"].as_str().map(|s| format!(" [{s}]")).unwrap_or_default();
                let ex = match (&info["exit"]["code"], &info["exit"]["signal"]) {
                    (Value::Null, Value::Null) => String::new(),
                    (Value::Null, signal) => format!(" (killed by signal {signal})"),
                    (code, _) => format!(" (exited {code})"),
                };
                let what = plain(&format!("{name} {cwd}{st}"), false);
                outln!("    {focus}{b} {}x{} pid {} {what}{ex}", info["cols"], info["rows"], info["pid"]);
            }
        }
    }
}

fn collect_leaves(n: &Value, out: &mut Vec<String>) {
    match n["type"].as_str() {
        Some("leaf") => out.push(n["block"].as_str().unwrap_or("").to_string()),
        Some("split") => {
            collect_leaves(&n["a"], out);
            collect_leaves(&n["b"], out);
        }
        _ => {}
    }
}

fn wait_cmd(c: &Client, block: &str, timeout: Option<u64>, text: Option<String>) -> i32 {
    let t = timeout.map(Duration::from_millis).unwrap_or(Duration::from_secs(365 * 86400)) + Duration::from_secs(5);
    if let Some(text) = text {
        return match c.call_timeout("terminal.wait_text", json!({"block": block, "text": text, "timeout_ms": timeout}), t) {
            Ok(_) => 0,
            Err(e) => die(exit_code(&e), e),
        };
    }
    match c.call_timeout("terminal.wait", json!({"block": block, "timeout_ms": timeout}), t) {
        Ok(v) => match (v["code"].as_i64(), v["signal"].as_i64()) {
            (Some(code_), _) => code_ as i32,
            (None, Some(sig)) => 128 + sig as i32,
            _ => 1,
        },
        Err(e) => die(exit_code(&e), e),
    }
}

fn main() {
    let text = |a: std::ffi::OsString| a.into_string().unwrap_or_else(|a| die(2, format!("{a:?} is not valid UTF-8")));
    let mut raw: Vec<String> = std::env::args_os().skip(1).map(text).collect();
    let mut args = Args { json: false, host: None, rest: vec![] };
    while let Some(first) = raw.first() {
        match first.as_str() {
            "--json" => {
                args.json = true;
                raw.remove(0);
            }
            "--host" | "-H" => {
                raw.remove(0);
                if raw.is_empty() {
                    die(2, "--host needs a value");
                }
                args.host = Some(raw.remove(0));
            }
            _ => break,
        }
    }
    // What follows a script is for the script.
    if raw.first().is_some_and(|c| c == "lua") && raw.get(1).is_some_and(|a| !a.starts_with('-')) {
        forget_own_terminal_elsewhere(&args.host);
        let (c, rx) = connect(&args.host, "cli");
        exit(script::run(c, rx, &raw[1..]));
    }
    // --json is accepted after the command too.
    if let Some(i) = raw.iter().position(|a| a == "--json") {
        if raw.iter().position(|a| a == "--").is_none_or(|d| i < d) {
            raw.remove(i);
            args.json = true;
        }
    }
    args.rest = raw;
    let Some(cmd) = args.rest.first().cloned() else {
        outln!("{HELP}");
        return;
    };
    let rest: Vec<String> = args.rest[1..].to_vec();
    let mut f = Flags::new(&rest);
    if f.has(&["--help", "-h"]) {
        outln!("{HELP}");
        return;
    }
    // `agent` is about the terminal it runs in, not about a server.
    if cmd != "agent" {
        forget_own_terminal_elsewhere(&args.host);
    }
    match cmd.as_str() {
        "help" | "-h" | "--help" => outln!("{HELP}"),
        "version" | "--version" => outln!("hearth {}", env!("CARGO_PKG_VERSION")),
        "proxy" => attach::proxy(!f.has(&["--no-start"]) && std::env::var_os(hearth_core::conn::NO_START_ENV).is_none()),
        "agent" => agent::main(&args, &rest),
        "lua" => {
            let pos = f.positional();
            let (c, rx) = connect(&args.host, "cli");
            exit(script::run(c, rx, &pos));
        }
        "attach" => {
            let given = f.opt(&["-t", "--target"]);
            let block = given.clone().unwrap_or_else(|| block_target(&mut f));
            let key = f.opt(&["--detach"]).unwrap_or("ctrl-]".into());
            f.at_most(0);
            let detach = attach::ctrl_key(&key);
            if detach.is_none() && key != "none" {
                die(2, format!("--detach {key}: give a key like ctrl-a, or none"));
            }
            let (c, rx) = connect(&args.host, "cli");
            // Its output would come back as its own output, for ever. A window
            // started from that terminal has its id too, but another shell.
            if std::env::var("HEARTH_BLOCK").is_ok_and(|own| own == block)
                && (given.is_none() || call(&c, "block.info", json!({"block": block}))["pid"] == unsafe { libc::getsid(0) }) {
                    die(2, format!("{block} is this terminal: pass another one with -t"));
                }
            exit(attach::attach(&c, rx, &block, detach));
        }
        "events" => {
            f.at_most(0);
            let (c, rx) = connect(&args.host, "cli");
            call(&c, "events.subscribe", json!({}));
            for m in rx {
                match m {
                    conn::Incoming::Event(v) => outln!("{}", serde_json::to_string(&v).unwrap()),
                    conn::Incoming::Closed(r) => die(7, r),
                    _ => {}
                }
            }
        }
        "server" => {
            let force = f.has(&["--force"]);
            let sub = f.at_most(1);
            match sub.first().map(|s| s.as_str()) {
                Some("start") => {
                    if !matches!(target(&args.host), Target::Unix(_)) {
                        die(2, "server start is for this computer; other hosts start theirs when you connect");
                    }
                    let started = conn::ensure_local_server().unwrap_or_else(|e| die(7, e));
                    print(&args, &json!({"started": started}), |_| outln!("{}", if started { "started" } else { "already running" }));
                }
                Some("status") | None => {
                    let (c, _rx) = connect(&args.host, "cli");
                    let v = call(&c, "server.status", json!({}));
                    print(&args, &v, |v| {
                        outln!("hearthd {} pid {} incarnation {}", v["version"].as_str().unwrap_or(""), v["pid"], v["incarnation"].as_str().unwrap_or(""));
                        outln!("socket {}", v["socket"].as_str().unwrap_or(""));
                        outln!("{} session(s), {} terminal(s), {} client(s)", v["sessions"], v["blocks"], v["clients"].as_array().map(|a| a.len()).unwrap_or(0));
                        if let Some(l) = v["listen"].as_array().filter(|l| !l.is_empty()) {
                            outln!("listening on {}", l.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", "));
                        }
                        if let Some(e) = v["save_error"].as_str() {
                            outln!("the layout is not saved: {e}");
                        }
                        for d in v["config"]["diagnostics"].as_array().into_iter().flatten() {
                            outln!("config: {}", d.as_str().unwrap_or(""));
                        }
                        if let Some(e) = v["config"]["error"].as_str() {
                            outln!("config error: {e}");
                        }
                    });
                }
                Some("stop") => {
                    // Not `connect`, which would start one.
                    let (c, rx) = match Client::connect_running(&target(&args.host), "cli", "hearth-cli") {
                        Ok(c) => c,
                        Err(ConnectError::NoServer(_)) => {
                            print(&args, &json!({"running": false}), |_| outln!("not running"));
                            return;
                        }
                        Err(e @ ConnectError::Rejected(_)) => die(6, e),
                        Err(e) => die(7, e),
                    };
                    let pid = call(&c, "server.status", json!({}))["pid"].as_u64().unwrap_or(0);
                    if let Err(e) = c.call("server.stop", json!({"force": force})) {
                        // The method's own name for the option.
                        die(exit_code(&e), e.to_string().replace("Pass force=true", "To do it: hearth server stop --force"));
                    }
                    // Until its programs have ended and it is gone: a command
                    // right after this must not reach it any more.
                    let end = Instant::now() + Duration::from_secs(15);
                    loop {
                        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                            Ok(Incoming::Closed(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => die(5, "the server is still stopping"),
                            Ok(_) => {}
                        }
                    }
                    // It may still be saying goodbye to others. systemd would
                    // not start a new one before it has ended.
                    let end = Instant::now() + Duration::from_secs(2);
                    while matches!(target(&args.host), Target::Unix(_)) && Instant::now() < end && std::fs::read_link(format!("/proc/{pid}/exe")).is_ok() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Some(o) => die(2, format!("unknown server command '{o}'")),
            }
        }
        _ => {
            let (c, _rx) = connect(&args.host, "cli");
            run_command(&args, &c, &cmd, &mut f);
        }
    }
}

fn run_command(args: &Args, c: &Client, cmd: &str, f: &mut Flags) {
    match cmd {
        "ls" | "list" => {
            f.at_most(0);
            ls(args, c)
        }
        "new" | "new-session" => {
            let mut p = json!({});
            if let Some(n) = f.opt(&["-n", "--name"]) {
                p["name"] = json!(n);
            }
            spawn_params(args, f, &mut p);
            f.at_most(0);
            let v = call(c, "session.create", p);
            print(args, &v, print_ids);
        }
        "tab" | "new-window" => {
            let mut p = json!({"session": session_target(f)});
            if let Some(n) = f.opt(&["-n", "--name"]) {
                p["name"] = json!(n);
            }
            spawn_params(args, f, &mut p);
            f.at_most(0);
            let v = call(c, "window.create", p);
            print(args, &v, print_ids);
        }
        "split" => {
            let mut p = json!({"block": block_target(f), "direction": f.opt(&["-d", "--direction"]).unwrap_or("right".into())});
            if let Some(r) = f.opt(&["--ratio"]) {
                p["ratio"] = json!(r.parse::<f64>().unwrap_or_else(|_| die(2, "--ratio must be a number")));
            }
            spawn_params(args, f, &mut p);
            f.at_most(0);
            let v = call(c, "block.split", p);
            print(args, &v, print_ids);
        }
        "run" => {
            let placement = f.opt(&["-p", "--placement"]).unwrap_or("window".into());
            let target = f.opt(&["-t", "--target"]).or_else(|| match placement.as_str() {
                "window" => std::env::var("HEARTH_SESSION").ok(),
                "session" => None,
                _ => std::env::var("HEARTH_BLOCK").ok(),
            });
            let wait = f.has(&["--wait"]);
            let close = f.has(&["--close"]);
            let mut p = json!({"placement": placement, "close_on_exit": close});
            if let Some(t) = target {
                p["target"] = json!(t);
            } else if placement != "session" {
                // Outside Hearth with no target: start a new session.
                p["placement"] = json!("session");
            }
            if let Some(n) = f.opt(&["-n", "--name"]) {
                p["name"] = json!(n);
            }
            spawn_params(args, f, &mut p);
            f.at_most(0);
            if p["command"].is_null() {
                die(2, "run needs a command after --");
            }
            let v = call(c, "terminal.run", p);
            if wait {
                let b = v["block"].as_str().unwrap_or("").to_string();
                print(args, &v, print_ids);
                exit(wait_cmd(c, &b, None, None));
            }
            print(args, &v, print_ids);
        }
        "send" => {
            let b = block_target(f);
            let paste = f.has(&["--paste"]);
            let text = f.positional().join(" ");
            call(c, "terminal.send_text", json!({"block": b, "text": text, "paste": paste}));
        }
        "keys" | "send-keys" => {
            let b = block_target(f);
            let keys = f.positional();
            call(c, "terminal.send_keys", json!({"block": b, "keys": keys}));
        }
        "capture" => {
            let b = block_target(f);
            let fmt = f.opt(&["--format", "-f"]).unwrap_or("text".into());
            let history = f.has(&["--history"]);
            let join = f.has(&["--join", "-J"]);
            f.at_most(0);
            let v = call(c, "terminal.capture", json!({"block": b, "format": fmt, "history": history, "join": join}));
            if v["truncated"] == true {
                eprintln!("hearth: the oldest lines are left out, there are too many");
            }
            print(args, &v, |v| out!("{}", v["content"].as_str().unwrap_or("")));
        }
        "wait" => {
            let b = block_target(f);
            let timeout = f.opt(&["--timeout"]).map(|t| t.parse().unwrap_or_else(|_| die(2, "--timeout is milliseconds")));
            let text = f.opt(&["--text"]);
            f.at_most(0);
            exit(wait_cmd(c, &b, timeout, text));
        }
        "info" => {
            let b = block_target(f);
            f.at_most(0);
            let v = call(c, "block.info", json!({"block": b}));
            print(args, &v, |v| outln!("{}", serde_json::to_string_pretty(v).unwrap()));
        }
        "status" => {
            let b = block_target(f);
            f.at_most(0);
            let v = call(c, "terminal.status", json!({"block": b}));
            print(args, &v, |v| {
                for r in v["records"].as_array().into_iter().flatten() {
                    let id = if r["id"] == "" { "(root)" } else { r["id"].as_str().unwrap_or("") };
                    let msg = r["msg"].as_str().map(hearth_core::osc7501::disarm).unwrap_or_default();
                    outln!("{id} {} {} {msg}", r["state"].as_str().unwrap_or(""), r["app"].as_str().unwrap_or(""));
                }
            });
        }
        "size" => {
            let b = block_target(f);
            let pos = f.at_most(2);
            let (cols, rows) = match (pos.first().and_then(|x| x.parse::<u64>().ok()), pos.get(1).and_then(|x| x.parse::<u64>().ok())) {
                (Some(a), Some(b)) => (a, b),
                _ => die(2, "usage: hearth size -t BLOCK COLS ROWS"),
            };
            call(c, "terminal.set_size", json!({"block": b, "cols": cols, "rows": rows}));
        }
        "rename" => {
            let pos = f.positional();
            if pos.len() < 3 {
                die(2, "usage: hearth rename session|window ID NAME");
            }
            let name = pos[2..].join(" ");
            match pos[0].as_str() {
                "session" => call(c, "session.rename", json!({"session": pos[1], "name": name})),
                "window" | "tab" => call(c, "window.rename", json!({"window": pos[1], "name": name})),
                _ => die(2, "rename session|window"),
            };
        }
        "kill" | "close" => {
            let b = block_target(f);
            f.at_most(0);
            call(c, "block.close", json!({"block": b}));
            wait_ended(c, &[b]);
        }
        "close-window" => {
            let pos = f.at_most(1);
            let id = pos.first().unwrap_or_else(|| die(2, "close-window WINDOW"));
            // By id, or by name when no id is the same.
            let (mut blocks, mut named) = (vec![], vec![]);
            for s in call(c, "session.list", json!({})).as_array().into_iter().flatten() {
                // One that is closed meanwhile is not an error.
                let v = c.call("session.view", json!({"session": s["id"]})).unwrap_or_default();
                for w in v["windows"].as_array().into_iter().flatten() {
                    if w["id"] == id.as_str() {
                        leaves(&w["layout"], &mut blocks);
                    } else if w["name"] == id.as_str() {
                        leaves(&w["layout"], &mut named);
                    }
                }
            }
            if blocks.is_empty() {
                blocks = named;
            }
            call(c, "window.close", json!({"window": id}));
            wait_ended(c, &blocks);
        }
        "close-session" => {
            let pos = f.at_most(1);
            let id = pos.first().unwrap_or_else(|| die(2, "close-session SESSION"));
            let mut blocks = vec![];
            for w in call(c, "session.view", json!({"session": id}))["windows"].as_array().into_iter().flatten() {
                leaves(&w["layout"], &mut blocks);
            }
            call(c, "session.close", json!({"session": id}));
            wait_ended(c, &blocks);
        }
        "focus" => {
            let b = block_target(f);
            let mut p = json!({"block": b});
            if let Some(d) = f.opt(&["-d", "--direction"]) {
                p["direction"] = json!(d);
            }
            f.at_most(0);
            let v = call(c, "block.focus", p);
            print(args, &v, print_ids);
        }
        "zoom" => {
            let b = block_target(f);
            f.at_most(0);
            let v = call(c, "block.zoom", json!({"block": b}));
            print(args, &v, |v| outln!("zoom {}", v["zoom"]));
        }
        "resize" => {
            let b = block_target(f);
            let d = f.opt(&["-d", "--direction"]).unwrap_or_else(|| die(2, "resize needs -d DIR"));
            let amount: f64 = f.opt(&["--amount"]).map(|a| a.parse().unwrap_or_else(|_| die(2, "--amount is a fraction"))).unwrap_or(0.05);
            f.at_most(0);
            call(c, "block.resize", json!({"block": b, "direction": d, "amount": amount}));
        }
        "swap" => {
            let pos = f.at_most(2);
            if pos.len() != 2 {
                die(2, "usage: hearth swap BLOCK OTHER");
            }
            call(c, "block.swap", json!({"block": pos[0], "other": pos[1]}));
        }
        "move" => {
            let to = f.opt(&["--to"]).unwrap_or_else(|| die(2, "move needs --to TARGET"));
            let d = f.opt(&["-d", "--direction"]).unwrap_or("right".into());
            let pos = f.at_most(1);
            let b = pos.first().cloned().or_else(|| std::env::var("HEARTH_BLOCK").ok()).unwrap_or_else(|| die(2, "move BLOCK --to TARGET"));
            call(c, "block.move", json!({"block": b, "target": to, "direction": d}));
        }
        "balance" => {
            let w = f.opt(&["-w", "--window"]).unwrap_or_else(|| die(2, "balance -w WINDOW"));
            f.at_most(0);
            call(c, "layout.balance", json!({"window": w}));
        }
        "move-window" => {
            let pos = f.at_most(2);
            let (w, i) = match (pos.first(), pos.get(1).and_then(|x| x.parse::<u64>().ok())) {
                (Some(w), Some(i)) => (w.clone(), i),
                _ => die(2, "usage: hearth move-window WINDOW INDEX"),
            };
            call(c, "window.move", json!({"window": w, "index": i}));
        }
        "select-window" => {
            let pos = f.at_most(1);
            call(c, "window.select", json!({"window": pos.first().unwrap_or_else(|| die(2, "select-window WINDOW"))}));
        }
        "api" => {
            let pos = f.at_most(3);
            match pos.first().map(|s| s.as_str()) {
                Some("list") | None => {
                    let v = call(c, "api.list", json!({}));
                    print(args, &v, |v| {
                        for m in v.as_array().into_iter().flatten() {
                            outln!("{:<22} {}", m["name"].as_str().unwrap_or(""), m["summary"].as_str().unwrap_or(""));
                        }
                    });
                }
                Some("describe") => {
                    let m = pos.get(1).unwrap_or_else(|| die(2, "api describe METHOD"));
                    let v = call(c, "api.describe", json!({"method": m}));
                    outln!("{}", serde_json::to_string_pretty(&v).unwrap());
                }
                Some("call") => {
                    let m = pos.get(1).unwrap_or_else(|| die(2, "api call METHOD [JSON]"));
                    let p: Value = match pos.get(2) {
                        Some(j) => serde_json::from_str(j).unwrap_or_else(|e| die(2, format!("params are not JSON: {e}"))),
                        None => json!({}),
                    };
                    let v = call(c, m, p);
                    outln!("{}", serde_json::to_string_pretty(&v).unwrap());
                }
                Some(o) => die(2, format!("unknown api command '{o}'")),
            }
        }
        "action" => {
            let pos = f.positional();
            match pos.first().map(|s| s.as_str()) {
                Some("list") | None => {
                    let v = call(c, "action.list", json!({}));
                    print(args, &v, |v| {
                        for a in v.as_array().into_iter().flatten() {
                            outln!("{:<20} {}", a["name"].as_str().unwrap_or(""), a["title"].as_str().unwrap_or(""));
                        }
                    });
                }
                Some("run") => {
                    let name = pos.get(1).unwrap_or_else(|| die(2, "action run NAME [key=value...]"));
                    let actions = call(c, "action.list", json!({}));
                    let is_text = |k: &str| {
                        let spec = actions.as_array().into_iter().flatten().find(|a| a["name"] == name.as_str());
                        spec.is_some_and(|a| a["args"].as_array().into_iter().flatten().any(|x| x["name"] == k && x["type"] == "string"))
                    };
                    let mut a = serde_json::Map::new();
                    for kv in &pos[2..] {
                        let (k, v) = kv.split_once('=').unwrap_or_else(|| die(2, format!("argument '{kv}' is not key=value")));
                        // Numbers and booleans are typed, unless the action wants text.
                        let typed = serde_json::from_str(v).ok().filter(|x: &Value| !x.is_object() && !x.is_array() && !is_text(k));
                        let val = typed.unwrap_or(json!(v));
                        a.insert(k.to_string(), val);
                    }
                    let mut p = json!({"name": name, "args": a});
                    if let Ok(b) = std::env::var("HEARTH_BLOCK") {
                        p["block"] = json!(b);
                    }
                    let run = |p: &Value| c.call_timeout("action.run", p.clone(), Duration::from_secs(600));
                    let v = run(&p)
                        .or_else(|e| {
                            if !Client::is_unknown_parameter(&e, "block") {
                                return Err(e);
                            }
                            p.as_object_mut().unwrap().remove("block");
                            run(&p)
                        })
                        .unwrap_or_else(|e| die(exit_code(&e), e));
                    print(args, &v, |v| {
                        if !v["result"].is_null() {
                            outln!("{}", serde_json::to_string_pretty(&v["result"]).unwrap())
                        }
                    });
                }
                Some(o) => die(2, format!("unknown action command '{o}'")),
            }
        }
        "config" => {
            let pos = f.at_most(1);
            match pos.first().map(|s| s.as_str()) {
                Some("reload") => {
                    let v = call(c, "config.reload", json!({}));
                    print(args, &v, |v| {
                        match v["error"].as_str() {
                            Some(e) => outln!("reload failed, previous configuration kept:\n{e}"),
                            None => outln!("reloaded"),
                        }
                        for d in v["diagnostics"].as_array().into_iter().flatten() {
                            outln!("warning: {}", d.as_str().unwrap_or(""));
                        }
                    });
                    if v["ok"] != true {
                        exit(1);
                    }
                }
                Some("show") | None => {
                    let v = call(c, "config.get", json!({}));
                    outln!("{}", serde_json::to_string_pretty(&v).unwrap());
                }
                Some(o) => die(2, format!("unknown config command '{o}'")),
            }
        }
        other => die(2, format!("unknown command '{other}'; see hearth help")),
    }
}
