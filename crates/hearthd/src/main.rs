//! hearthd: the Hearth server. Owns sessions, PTYs and programs; clients
//! attach and detach without affecting them.

use hearth_core::paths;
use hearthd::server::{Options, Server};
use hearthd::sync::Lock;
use hearthd::{lua, persist, remote, scope};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: hearthd [--socket PATH] [--config FILE] [--listen tcp:ADDR:PORT]... [--auto-exit] [--no-persist] [--no-restore]";

fn peer_uid(fd: i32) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut _, &mut len) };
    (r == 0).then_some(cred.uid)
}

/// Holds `<socket>.lock` while this server owns the socket. Two servers that
/// start together would otherwise each remove the other's socket as stale, and
/// leave one running, with its shells, where no client can reach it.
fn lock_socket(socket: &std::path::Path) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    let mut path = socket.as_os_str().to_owned();
    path.push(".lock");
    let path = std::path::PathBuf::from(path);
    let f = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return Err(format!("a server is already running at {}", socket.display()));
        }
        if Instant::now() > deadline {
            return Err(format!("another server holds {}", path.display()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The signal that asked the server to stop.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: i32) {
    SIGNAL.store(sig, Ordering::Relaxed);
}

/// Holds the state directory, so that only one server restores and saves the
/// layout: another one, at its own socket, would mix the two up. An error when
/// another one has it.
fn lock_state() -> Result<Option<std::fs::File>, String> {
    use std::os::fd::AsRawFd;
    let dir = paths::state_dir();
    let path = dir.join("lock");
    let file = paths::ensure_private_dir(&dir).and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&path).or_else(|_| std::fs::File::open(&path)));
    // Not possible now (a full disk): saving says so, and tries again.
    let Ok(f) = file else { return Ok(None) };
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
        return Err(format!("another server saves its layout in {}", dir.display()));
    }
    Ok(Some(f))
}

fn main() {
    // Each terminal has its own reader thread. With glibc's default of one
    // memory pool per thread, memory freed by closed terminals stays
    // fragmented across many pools; two pools keep the server's footprint
    // close to what it actually uses (see packaging/soak.sh).
    unsafe { libc::mallopt(libc::M_ARENA_MAX, 2) };
    let mut socket = paths::socket_path();
    let mut config = lua::config_path();
    let mut auto_exit = false;
    let mut persist = true;
    let mut restore = true;
    let mut listen = vec![];
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket" => socket = args.next().expect(USAGE).into(),
            "--config" => config = args.next().expect(USAGE).into(),
            "--listen" => listen.push(args.next().expect(USAGE)),
            "--auto-exit" => auto_exit = true,
            "--no-persist" => persist = false,
            "--no-restore" => restore = false,
            "--version" => {
                println!("hearthd {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }

    hearthd::pty::raise_file_limit();

    // Handled, not blocked: a program that the config starts (`os.execute`)
    // would inherit that, and could not be ended.
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            let mut a: libc::sigaction = std::mem::zeroed();
            // Under `nohup` it stays ignored.
            if libc::sigaction(s, std::ptr::null(), &mut a) == 0 && a.sa_sigaction != libc::SIG_IGN {
                a.sa_sigaction = on_signal as extern "C" fn(i32) as usize;
                a.sa_flags = libc::SA_RESTART;
                libc::sigaction(s, &a, std::ptr::null_mut());
            }
        }
    }

    if let Some(dir) = socket.parent() {
        if let Err(e) = paths::ensure_private_dir(dir) {
            eprintln!("hearthd: runtime directory {}: {e}", dir.display());
            std::process::exit(1);
        }
    }
    let lock = lock_socket(&socket).unwrap_or_else(|e| {
        eprintln!("hearthd: {e}");
        std::process::exit(1);
    });
    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        eprintln!("hearthd: a server is already running at {}", socket.display());
        std::process::exit(1);
    }
    if socket.exists() {
        // Only remove a stale socket that is ours.
        if let Err(e) = paths::check_socket_owner(&socket) {
            eprintln!("hearthd: refusing to replace {}: {e}", socket.display());
            std::process::exit(1);
        }
        let _ = std::fs::remove_file(&socket);
    }
    let listener = match UnixListener::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("hearthd: bind {}: {e}", socket.display());
            std::process::exit(1);
        }
    };
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));

    let state_lock = if persist { lock_state() } else { Ok(None) };
    let mut unsaved = None;
    if let Err(e) = &state_lock {
        eprintln!("hearthd: {e}; persistence disabled for this run");
        unsaved = Some(e.to_string());
        persist = false;
    }
    let (server, notices) = Server::new(Options { socket: socket.clone(), auto_exit, persist: AtomicBool::new(persist), listen: Mutex::new(vec![]) });
    if let Err(e) = server.lua.load_file(config.clone()) {
        eprintln!("hearthd: config: {e} (continuing with defaults)");
    }
    let settings = server.lua.settings();

    let mut persist_ok = persist;
    if persist && restore && settings.restore {
        match persist::load() {
            Ok(Some(saved)) => match persist::restore(&server, saved) {
                Ok(n) => eprintln!("hearthd: restored layout with {n} new shell(s)"),
                Err(e) => {
                    eprintln!("hearthd: {e}; persistence disabled for this run");
                    unsaved = Some(e.to_string());
                    persist_ok = false;
                }
            },
            Ok(None) => {}
            Err(e) => {
                eprintln!("hearthd: {e}; persistence disabled for this run");
                unsaved = Some(e);
                persist_ok = false;
            }
        }
    }
    if persist_ok && server.lua.loaded().error.is_none() {
        // Read by now, or not wanted any more.
        persist::remove_text();
    }
    server.opts.persist.store(persist_ok, Ordering::Relaxed);
    {
        let mut core = server.core.lk();
        (core.dirty, core.unsaved) = (true, unsaved);
    }

    {
        let s = server.clone();
        std::thread::Builder::new()
            .name("notices".into())
            .spawn(move || {
                for n in notices {
                    // A bug in one notice must not stop events for everyone.
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.handle_notice(n)));
                    if r.is_err() {
                        eprintln!("hearthd: an event failed to process; continuing");
                    }
                }
            })
            .unwrap();
    }
    {
        let s = server.clone();
        std::thread::Builder::new()
            .name("accept".into())
            .spawn(move || {
                use std::os::fd::AsRawFd;
                let me = unsafe { libc::getuid() };
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        // Out of file descriptors, most likely: do not spin.
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    };
                    if peer_uid(stream.as_raw_fd()) != Some(me) {
                        // Another account must not reach our terminals.
                        continue;
                    }
                    let s = s.clone();
                    std::thread::spawn(move || {
                        let r = stream.try_clone().unwrap();
                        let _ = stream.set_write_timeout(Some(hearthd::conn::WRITE_TIMEOUT));
                        s.serve_stream(r, hearthd::conn::Outgoing(stream), format!("uid:{me}"), "unix");
                    });
                }
            })
            .unwrap();
    }
    let mut listeners = remote::Listeners::new(listen);
    eprintln!("hearthd {} listening on {}", env!("CARGO_PKG_VERSION"), socket.display());

    let mut idle_since: Option<Instant> = None;
    let mut looked = Instant::now();
    while !server.stop.load(Ordering::Relaxed) {
        let sig = SIGNAL.load(Ordering::Relaxed);
        if sig != 0 {
            eprintln!("hearthd: signal {sig}, stopping");
            server.stop.store(true, Ordering::Relaxed);
            break;
        }
        listeners.update(&server);
        std::thread::sleep(Duration::from_millis(200));
        if looked.elapsed() > Duration::from_secs(5) {
            server.check_saved();
            looked = Instant::now();
        }
        server.persist_now();
        if std::mem::take(&mut server.core.lk().trim_due) {
            // glibc keeps freed memory in per-thread pools; each terminal had
            // its own reader thread, so give it back once they are gone.
            unsafe { libc::malloc_trim(0) };
        }
        if auto_exit {
            if server.idle() {
                let t = *idle_since.get_or_insert_with(Instant::now);
                if t.elapsed() > Duration::from_secs(30) {
                    eprintln!("hearthd: no sessions or clients for 30s, exiting");
                    break;
                }
            } else {
                idle_since = None;
            }
        }
    }
    server.check_saved();
    server.save_and_stop_saving();
    let _ = std::fs::remove_file(&socket);
    // The next server may start while this one ends its programs.
    drop(state_lock);
    drop(lock);
    // Hang up. Programs may save now: they have their terminal, to print to,
    // until the last one there is gone or 3 s are over. Those that ignore the
    // hangup see it close then, and have 3 s more before SIGKILL, or they would
    // outlive the server. What a shell had started and left is not waited for
    // after that: the scopes end it.
    let blocks: Vec<_> = {
        let core = server.core.lk();
        core.blocks.values().chain(core.finished.iter()).cloned().collect()
    };
    let deadline = Instant::now() + Duration::from_millis(6500);
    let close = Instant::now() + Duration::from_secs(3);
    for b in &blocks {
        b.kill_after(Duration::from_secs(6));
    }
    for b in &blocks {
        b.wait_closed(close.saturating_duration_since(Instant::now()));
        b.release();
    }
    for b in &blocks {
        b.wait_exit(Some(deadline.saturating_duration_since(Instant::now())));
    }
    scope::end_bound();
    // Last messages: the answer to `server stop`, and why the connection ends.
    std::thread::sleep(Duration::from_millis(100));
    let conns: Vec<_> = server.core.lk().clients.values().map(|c| c.conn.clone()).collect();
    for c in &conns {
        c.close("the server stopped");
    }
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end && !conns.iter().all(|c| c.finished.load(Ordering::Relaxed)) {
        std::thread::sleep(Duration::from_millis(2));
    }
}
