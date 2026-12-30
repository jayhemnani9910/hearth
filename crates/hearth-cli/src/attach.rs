//! `hearth attach` (view a terminal inside the current terminal) and
//! `hearth proxy` (stdio bridge used by the ssh transport).

use crate::die;
use hearth_core::conn::{Client, Incoming};
use hearth_core::scan::QueryFilter;
use serde_json::json;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// The byte of a key given as "ctrl-a" or "C-a". None if it is no such key.
pub fn ctrl_key(s: &str) -> Option<u8> {
    let c = ["ctrl-", "ctrl+", "Ctrl-", "Ctrl+", "C-"].iter().find_map(|p| s.strip_prefix(p))?;
    match c.as_bytes() {
        [c @ (b'a'..=b'z' | b'A'..=b'Z' | b'[' | b'\\' | b']' | b'^' | b'_')] => Some(c & 0x1f),
        _ => None,
    }
}

fn winsize() -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // The output may go to a file (`| tee log`).
    [1, 0, 2].into_iter().find_map(|fd| (unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0).then_some((ws.ws_col, ws.ws_row)))
}

/// The signal that asked this command to end.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: i32) {
    SIGNAL.store(sig, Ordering::Relaxed);
}

/// Written to when the window has another size.
static RESIZED: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_winch(_: i32) {
    unsafe { libc::write(RESIZED.load(Ordering::Relaxed), b"w".as_ptr().cast(), 1) };
}

/// A pipe that can be read when the window has another size.
fn resizes() -> i32 {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == 0 {
        RESIZED.store(fds[1], Ordering::Relaxed);
        unsafe { libc::signal(libc::SIGWINCH, on_winch as extern "C" fn(i32) as usize) };
    }
    fds[0]
}

struct Raw(Option<libc::termios>);

impl Raw {
    fn enter() -> Raw {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Raw(None);
            }
            let orig = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Raw(Some(orig))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        }
    }
}

/// Output waiting for a slow terminal (ssh from a phone) before the current
/// screen is asked for instead: about 5 s at 200 kB/s.
const MAX_BEHIND: usize = 1 << 20;

/// For answers that are only a courtesy.
const LINK_TIMEOUT: Duration = Duration::from_secs(2);

/// Exit status as a shell reports it, like `hearth wait`: 128 + signal.
fn status(exit: &serde_json::Value) -> i32 {
    match (exit["code"].as_i64(), exit["signal"].as_i64()) {
        (Some(code), _) => code as i32,
        (None, Some(sig)) => 128 + sig as i32,
        _ => 1,
    }
}

pub fn attach(c: &Client, rx: Receiver<Incoming>, block: &str, detach_key: Option<u8>) -> i32 {
    // Asked again when resynchronizing: the window may have changed since.
    let attach = |c: &Client| {
        let mut p = json!({"block": block});
        if let Some((cols, rows)) = winsize() {
            (p["cols"], p["rows"]) = (cols.into(), rows.into());
        }
        c.call("terminal.attach", p)
    };
    c.limit_backlog(MAX_BEHIND);
    // terminal.exit and terminal.eof are bus events; without this, attach never ends.
    c.call("events.subscribe", json!({})).unwrap_or_else(|e| die(crate::exit_code(&e), e));
    let winch = resizes();
    let first_size = winsize();
    let info = attach(c).unwrap_or_else(|e| die(crate::exit_code(&e), e));
    // Exit or eof that came before the subscription: no event will follow.
    let before = c.call("block.info", json!({"block": block})).unwrap_or_default();
    let (exited, eof) = (before["exit"].is_object(), before["eof"] == true);
    let sub = Arc::new(std::sync::atomic::AtomicU32::new(info["sub"].as_u64().unwrap_or(0) as u32));
    // Typing into this terminal claims size ownership.
    if winsize().is_some() {
        let _ = c.call("block.own", json!({"block": block, "mode": "take"}));
    }
    // The terminal is put right before it ends.
    for s in [libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(s, on_signal as extern "C" fn(i32) as usize) };
    }
    let raw = Raw::enter();
    let done = Arc::new(AtomicBool::new(false));
    let code = Arc::new(std::sync::atomic::AtomicI32::new(if exited { status(&before["exit"]) } else { 0 }));

    std::thread::scope(|scope| {
        let d = done.clone();
        let s2 = sub.clone();
        let code2 = code.clone();
        let block_id = block.to_string();
        scope.spawn(move || {
            let mut out = std::io::stdout().lock();
            let mut filter = QueryFilter::new();
            let mut shown = false;
            // The end is both: exit gives the code, eof the last output. Either can come first.
            let (mut exit_seen, mut eof_seen) = (exited, eof);
            let mut last = Instant::now();
            while !d.load(Ordering::Relaxed) {
                let m = rx.recv_timeout(Duration::from_millis(100));
                // The events of all terminals come here.
                let ours = match &m {
                    Ok(Incoming::Event(v)) => v["data"]["block"] == block_id.as_str() || v["event"] == "terminal.lost",
                    m => m.is_ok(),
                };
                // Both ends seen, the screen drawn and nothing left queued.
                // Only ever sets done, so a detach is never undone.
                if !ours && shown && exit_seen && eof_seen && last.elapsed() >= Duration::from_millis(100) {
                    d.store(true, Ordering::Relaxed);
                }
                let Ok(m) = m else { continue };
                match m {
                    Incoming::Snapshot { sub, bytes, .. } if sub == s2.load(Ordering::Relaxed) => {
                        filter = QueryFilter::new();
                        // Also takes what the terminal around it had to scroll
                        // back to. Old lines there would come into view when it
                        // gets taller, and programs draw in the wrong rows.
                        let _ = out.write_all(b"\x1bc");
                        let _ = out.write_all(&filter.push(&bytes));
                        shown = true;
                    }
                    Incoming::Data { sub, bytes, .. } if sub == s2.load(Ordering::Relaxed) && !bytes.is_stale() => {
                        let _ = out.write_all(&filter.push(&bytes));
                    }
                    Incoming::Event(v) => match v["event"].as_str() {
                        Some("terminal.exit") if v["data"]["block"] == block_id.as_str() => {
                            code2.store(status(&v["data"]), Ordering::Relaxed);
                            exit_seen = true;
                        }
                        Some("terminal.eof") if v["data"]["block"] == block_id.as_str() => {
                            eof_seen = true;
                        }
                        Some("terminal.lost") if v["data"]["sub"] == s2.load(Ordering::Relaxed) => {
                            // Re-attach for a fresh snapshot; nothing was replayed twice.
                            let _ = out.write_all(b"\r\n[hearth: viewer fell behind; resynchronizing]\r\n");
                            if let Ok(i) = attach(c) {
                                let old = s2.swap(i["sub"].as_u64().unwrap_or(0) as u32, Ordering::Relaxed);
                                let _ = c.call("terminal.detach", json!({"sub": old}));
                            }
                        }
                        _ => {}
                    },
                    Incoming::Closed(r) => {
                        let _ = write!(out, "\r\n[hearth: {r}]\r\n");
                        if !exit_seen {
                            code2.store(7, Ordering::Relaxed);
                        }
                        d.store(true, Ordering::Relaxed);
                    }
                    _ => {}
                }
                let _ = out.flush();
                if ours {
                    last = Instant::now();
                }
            }
        });
        let d = done.clone();
        let s3 = sub.clone();
        scope.spawn(move || {
            let mut last = first_size;
            while !d.load(Ordering::Relaxed) {
                let mut pfd = libc::pollfd { fd: winch, events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut pfd, 1, 250) } > 0 {
                    let mut buf = [0u8; 64];
                    unsafe { libc::read(winch, buf.as_mut_ptr().cast(), buf.len()) };
                }
                let now = winsize();
                if now != last {
                    if let Some((cols, rows)) = now {
                        let _ = c.call_timeout("terminal.resize", json!({"sub": s3.load(Ordering::Relaxed), "cols": cols, "rows": rows}), LINK_TIMEOUT);
                    }
                    last = now;
                }
            }
        });
        // Input: stdin -> input frames (poll so we notice exit).
        let mut seq = 0u64;
        let mut buf = [0u8; 4096];
        while !done.load(Ordering::Relaxed) && SIGNAL.load(Ordering::Relaxed) == 0 {
            let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut pfd, 1, 100) } <= 0 {
                continue;
            }
            // Not through std's stdin: what it reads ahead, poll does not see.
            let n = match unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) } {
                n if n > 0 => n as usize,
                _ => break,
            };
            let chunk = &buf[..n];
            let (send, detach) = match chunk.iter().position(|b| Some(*b) == detach_key) {
                Some(i) => (&chunk[..i], true),
                None => (chunk, false),
            };
            if !send.is_empty() {
                seq += 1;
                let _ = c.send_input(sub.load(Ordering::Relaxed), seq, send);
            }
            if detach {
                break;
            }
        }
        done.store(true, Ordering::Relaxed);
        let sig = SIGNAL.load(Ordering::Relaxed);
        if sig != 0 {
            // The output may go to something that no longer reads.
            let tty = raw.0;
            std::thread::spawn(move || {
                std::thread::sleep(LINK_TIMEOUT * 2 + Duration::from_secs(1));
                drop(Raw(tty));
                std::process::exit(128 + sig);
            });
        }
    });
    drop(raw);
    // Leave our own terminal sane: main screen, cursor visible, modes off (also
    // focus reports), whole screen scrolls, usual cursor shape and colors. Some of
    // that moves the cursor to the top: go on below all text.
    let _ = write!(std::io::stdout(), "\x1b[?1049l\x1b[?25h\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1005l\x1b[?1006l\x1b[?6l\x1b[?7h\x1b[4l\x1b[r\x1b[999;1H\x1b[0 q\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\\x1b[0m\r\n[detached from {block}]\r\n");
    let _ = std::io::stdout().flush();
    // Last: the link may be dead, and that must not keep the terminal as it was.
    let _ = c.call_timeout("terminal.detach", json!({"sub": sub.load(Ordering::Relaxed)}), LINK_TIMEOUT);
    match SIGNAL.load(Ordering::Relaxed) {
        0 => code.load(Ordering::Relaxed),
        sig => 128 + sig,
    }
}

pub fn proxy(start: bool) -> ! {
    let sock = hearth_core::paths::socket_path();
    if !start {
        if std::os::unix::net::UnixStream::connect(&sock).is_err() {
            die(7, hearth_core::conn::NOT_RUNNING);
        }
    } else if let Err(e) = hearth_core::conn::ensure_local_server() {
        die(7, e);
    }
    let s = std::os::unix::net::UnixStream::connect(&sock).unwrap_or_else(|e| die(7, format!("{}: {e}", sock.display())));
    let mut r = s.try_clone().unwrap();
    let mut w = s;
    // Plain read/write loops on the raw descriptors: no buffering, so each
    // frame is forwarded as soon as it arrives.
    use std::os::fd::FromRawFd;
    let t = std::thread::spawn(move || {
        let mut out = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(1) });
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 || out.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        // The other end sees this only when the whole bridge is gone, and the
        // loop below may wait for ever.
        std::process::exit(0)
    });
    let mut inp = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(0) });
    let mut buf = vec![0u8; 1 << 16];
    while let Ok(n) = inp.read(&mut buf) {
        if n == 0 || w.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = w.shutdown(std::net::Shutdown::Write);
    let _ = t.join();
    std::process::exit(0)
}
